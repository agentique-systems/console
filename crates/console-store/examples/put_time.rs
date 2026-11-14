//! Measures `Store::put_blob` and `Store::get_blob` for a 256 KiB blob, the content flush
//! size of spec §10.2: the median of 100 calls with distinct content, on the real file system
//! with whatever antivirus is active (spec §10.1: gates run with Defender on).
//!
//! ```text
//! pwsh scripts/cargo-slot.ps1 run -p console-store --example put_time
//! ```

use std::time::{Duration, Instant};

use console_store::Store;

const LEN: usize = 256 * 1024;
const RUNS: usize = 100;

/// Distinct, incompressible content per run.
fn content(run: usize) -> Vec<u8> {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64 ^ (run as u64 + 1);
    let mut bytes = Vec::with_capacity(LEN);
    while bytes.len() < LEN {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        bytes.extend_from_slice(&state.to_le_bytes());
    }
    bytes
}

fn summary(label: &str, mut samples: Vec<Duration>) {
    samples.sort();
    let at = |percent: usize| samples[(samples.len() - 1) * percent / 100];
    println!(
        "{label}: median {:.2?}, min {:.2?}, p90 {:.2?}, max {:.2?} ({} runs, {} KiB each)",
        at(50),
        at(0),
        at(90),
        at(100),
        samples.len(),
        LEN / 1024
    );
}

fn main() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut store = Store::open(&dir.path().join("store"))?;
    println!("store root: {}", store.root().display());

    let mut puts = Vec::with_capacity(RUNS);
    let mut ids = Vec::with_capacity(RUNS);
    for run in 0..RUNS {
        let bytes = content(run);
        let started = Instant::now();
        let id = store.put_blob(&bytes)?;
        puts.push(started.elapsed());
        ids.push(id);
    }

    let mut gets = Vec::with_capacity(RUNS);
    for id in &ids {
        let started = Instant::now();
        let bytes = store.get_blob(id)?;
        gets.push(started.elapsed());
        anyhow::ensure!(
            bytes.is_some_and(|bytes| bytes.len() == LEN),
            "blob {id} did not read back"
        );
    }

    summary("put_blob", puts);
    summary("get_blob", gets);
    Ok(())
}

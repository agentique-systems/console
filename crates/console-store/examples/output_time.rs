//! Writes 100,000 output lines of one run through `OutputWriter` and `Txn::publish` with the
//! spec §10.2 flush policy (publish whenever 256 KB are unflushed), then reads them back by
//! range. Indicative numbers on the real file system with whatever antivirus is active.
//!
//! ```text
//! pwsh scripts/cargo-slot.ps1 run -p console-store --example output_time
//! ```

use std::time::{Duration, Instant};

use console_domain::document::Document;
use console_domain::env::ExecEnv;
use console_domain::ids::{CellId, DocumentId, KernelSessionId, ProfileId, RunId, SurfaceId};
use console_domain::kernel::{
    KernelEvent, KernelLevel, KernelSession, LaunchSpec, Profile, TerminalSize,
};
use console_domain::output::{Color, LogicalLine, OutputSource, Style, StyleRun, StyledText};
use console_domain::run::RunOrigin;
use console_domain::time::Timestamp;
use console_domain::workspace::Surface;
use console_store::output::FLUSH_BYTES;
use console_store::{KernelSessionRecord, Store};

const LINES: u64 = 100_000;

/// A compiler-like line of about 80 characters; every fourth one has a coloured prefix.
fn line(i: u64) -> LogicalLine {
    let text = format!(
        "   Compiling crate-{i:06} v0.{}.{} (C:\\src\\workspace\\crates\\c{i})",
        i % 7,
        i % 13
    );
    let cells = text.chars().count() as u32;
    let styles = if i.is_multiple_of(4) {
        let green = Style { fg: Color::Indexed(2), ..Style::default() };
        vec![StyleRun { len: 12, style: green }]
    } else {
        Vec::new()
    };
    LogicalLine {
        text: StyledText::new(text, styles, Vec::new()).unwrap(),
        cells,
        continues: false,
    }
}

fn record(kernel: &KernelSession) -> KernelSessionRecord {
    KernelSessionRecord {
        info: kernel.info(),
        runs_started: kernel.runs_started(),
        started_at: Timestamp(0),
        ended_at: None,
    }
}

fn main() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("store");
    let mut store = Store::open(&root)?;

    // A surface with a running run, stored as the daemon would.
    let launch = LaunchSpec {
        env: ExecEnv::Host,
        program: "pwsh".into(),
        args: Vec::new(),
        cwd: None,
        env_overrides: Vec::new(),
        level: KernelLevel::Full,
    };
    let profile = Profile { id: ProfileId::new(), name: "pwsh".into(), launch };
    let mut surface =
        Surface::new(SurfaceId::new(), "bench".into(), DocumentId::new(), profile.id)?;
    let mut kernel = KernelSession::new(
        KernelSessionId::new(),
        surface.id,
        profile.launch.clone(),
        TerminalSize::new(120, 40)?,
    )?;
    kernel.apply(KernelEvent::Hello(KernelLevel::Full))?;
    let mut document = Document::new(surface.document, surface.id);
    let (cell, run) = (CellId::new(), RunId::new());
    let queued =
        document.append_command(cell, run, kernel.id(), "cargo build".into(), RunOrigin::User)?;
    kernel.submit(run)?;
    kernel.dispatch();
    let number = kernel.run_started(run)?;
    let started = document.start_run(run, number, Timestamp(1), None, true)?;
    let mut txn = store.begin()?;
    txn.put_profile(&profile)?;
    txn.insert_surface(&surface)?;
    txn.insert_kernel_session(&record(&kernel))?;
    let before = surface.revision;
    surface.bind_kernel(&kernel, None)?;
    txn.update_surface(&surface, before)?;
    txn.apply_delta(&queued)?;
    txn.apply_delta(&started)?;
    txn.commit()?;

    let source = OutputSource::Run(run);
    let lines: Vec<LogicalLine> = (0..LINES).map(line).collect();
    let text_bytes: u64 = lines.iter().map(|l| l.text.text().len() as u64).sum();

    // Write: append in batches of 64 lines (a host message), publish at 256 KB.
    let mut writer = store.output_writer(source)?;
    let (mut publishes, mut publish_time, mut ack) = (0u32, Duration::ZERO, 0u64);
    let started_at = Instant::now();
    for (batch, chunk) in lines.chunks(64).enumerate() {
        writer.append(batch as u64 * 64, chunk)?;
        ack += 1;
        let last = (batch + 1) * 64 >= LINES as usize;
        if writer.pending_bytes() >= FLUSH_BYTES || last {
            let t = Instant::now();
            let mut txn = store.begin()?;
            let size = txn.publish(&mut writer)?;
            txn.set_acked_seq(kernel.id(), ack)?;
            let grown = document.grow_output(source, size)?;
            txn.apply_delta(&grown)?;
            txn.commit()?;
            publish_time += t.elapsed();
            publishes += 1;
        }
    }
    let write = started_at.elapsed();
    assert_eq!(store.output_size(source)?.lines, LINES);
    drop(store);

    let chunk_files: Vec<_> = walk(&root.join("output"));
    let disk: u64 = chunk_files.iter().map(|p| std::fs::metadata(p).map_or(0, |m| m.len())).sum();

    // Read: a fresh open, then the whole stream in 1,000-line fetches, then 200 scattered
    // 100-line fetches.
    let store = Store::open(&root)?;
    let t = Instant::now();
    let mut read = 0u64;
    for start in (0..LINES).step_by(1_000) {
        let range = store.read_lines(source, start..start + 1_000)?;
        anyhow::ensure!(
            range.lines[..] == lines[start as usize..start as usize + range.lines.len()]
        );
        read += range.lines.len() as u64;
    }
    let sequential = t.elapsed();
    anyhow::ensure!(read == LINES);
    let t = Instant::now();
    for k in 0..200u64 {
        let start = (k * 7_919) % (LINES - 100);
        let range = store.read_lines(source, start..start + 100)?;
        anyhow::ensure!(range.lines.len() == 100);
    }
    let scattered = t.elapsed();

    let mb = |bytes: u64, d: Duration| bytes as f64 / 1e6 / d.as_secs_f64();
    println!(
        "{LINES} lines, {:.1} MB of text, {} chunk files, {:.1} MB on disk",
        text_bytes as f64 / 1e6,
        chunk_files.len(),
        disk as f64 / 1e6
    );
    println!(
        "write: {write:.2?} total ({:.0} lines/s, {:.1} MB/s of text); {publishes} publishes, {:.2?} each on average",
        LINES as f64 / write.as_secs_f64(),
        mb(text_bytes, write),
        publish_time / publishes.max(1)
    );
    println!(
        "read: all lines in 1,000-line ranges {sequential:.2?} ({:.0} lines/s); 200 scattered 100-line ranges {scattered:.2?} ({:.2?} each)",
        LINES as f64 / sequential.as_secs_f64(),
        scattered / 200
    );
    Ok(())
}

fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(walk(&path));
        } else {
            found.push(path);
        }
    }
    found
}

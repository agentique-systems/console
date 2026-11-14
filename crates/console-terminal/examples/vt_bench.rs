//! Measurements for the VT-library comparison (ADR-011, spec §12.1, brief M0-03).
//!
//! Run it with `scripts/cargo-slot run -p console-terminal --example vt_bench` (add
//! `--features ghostty` to include that backend). Optional argument: megabytes of plain ASCII
//! to feed (default 64). The numbers go into `docs/progress/spikes/M0-03-vt.md` together with
//! the build profile they were taken with.
//!
//! Heap numbers come from a counting global allocator, so they cover Rust allocations only.
//! Process numbers (private bytes, working set) are read with PowerShell where it exists and
//! cover everything, including memory a native library allocates itself.

use std::alloc::{GlobalAlloc, Layout, System};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use console_terminal::{Chunk, MarkerScanner, ScreenOptions, VtScreen};

/// Counts live and peak heap bytes of the Rust allocator.
struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn grew(bytes: usize) {
    let live = LIVE.fetch_add(bytes, Ordering::Relaxed) + bytes;
    PEAK.fetch_max(live, Ordering::Relaxed);
}

// SAFETY: every method forwards to `System` with the caller's arguments unchanged and only
// adds bookkeeping, so the `GlobalAlloc` contract is upheld by `System`.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller upholds the contract of `GlobalAlloc::alloc`.
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            grew(layout.size());
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: the caller upholds the contract of `GlobalAlloc::dealloc`.
        unsafe { System.dealloc(pointer, layout) };
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: the caller upholds the contract of `GlobalAlloc::realloc`.
        let new_pointer = unsafe { System.realloc(pointer, layout, new_size) };
        if !new_pointer.is_null() {
            LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
            grew(new_size);
        }
        new_pointer
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn live() -> usize {
    LIVE.load(Ordering::Relaxed)
}

/// `(working set, private bytes)` of this process, if PowerShell can be asked.
fn process_memory() -> Option<(u64, u64)> {
    let script = format!(
        "$p = Get-Process -Id {}; \"$($p.WorkingSet64) $($p.PrivateMemorySize64)\"",
        std::process::id()
    );
    let output =
        Command::new("powershell").args(["-NoProfile", "-Command", &script]).output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let mut numbers = text.split_whitespace().map(str::parse::<u64>);
    Some((numbers.next()?.ok()?, numbers.next()?.ok()?))
}

fn mib(bytes: f64) -> f64 {
    bytes / (1024.0 * 1024.0)
}

fn report_memory(label: &str, heap_before: usize, process_before: Option<(u64, u64)>) {
    let heap = live() as f64 - heap_before as f64;
    print!("  {label}: rust heap {:+.2} MiB", mib(heap));
    if let (Some((ws_before, private_before)), Some((ws, private))) =
        (process_before, process_memory())
    {
        print!(
            ", private bytes {:+.2} MiB, working set {:+.2} MiB",
            mib(private as f64 - private_before as f64),
            mib(ws as f64 - ws_before as f64)
        );
    } else {
        print!(", process memory not available");
    }
    println!();
}

/// `megabytes` of 78 printable characters per line plus CR LF.
fn ascii_lines(megabytes: usize) -> Vec<u8> {
    let target = megabytes * 1024 * 1024;
    let mut data = Vec::with_capacity(target + 80);
    let mut line = 0usize;
    while data.len() < target {
        for column in 0..78 {
            data.push(b' ' + ((line + column) % 95) as u8);
        }
        data.extend_from_slice(b"\r\n");
        line += 1;
    }
    data
}

/// Lines of eight coloured words each, like compiler or `ls --color` output.
fn sgr_lines(megabytes: usize) -> Vec<u8> {
    let target = megabytes * 1024 * 1024;
    let mut data = Vec::with_capacity(target + 256);
    let mut line = 0usize;
    while data.len() < target {
        for word in 0..8 {
            let color = (line * 7 + word * 13) % 256;
            let piece = match word % 4 {
                0 => format!("\x1b[38;5;{color}mword{word}\x1b[0m "),
                1 => format!("\x1b[1;3{}mbold{word}\x1b[22;39m ", color % 8),
                2 => format!("\x1b[38;2;{color};{};90mrgb{word}\x1b[m ", 255 - color),
                _ => format!("\x1b[4;48;5;{color}mline{word}\x1b[0m "),
            };
            data.extend_from_slice(piece.as_bytes());
        }
        data.extend_from_slice(b"\r\n");
        line += 1;
    }
    data
}

/// Feeds `data` in 64 KiB pieces, harvesting after each, and returns megabytes per second.
fn throughput<S: VtScreen>(data: &[u8]) -> Result<(f64, usize), String> {
    let mut screen = S::new(80, 24, ScreenOptions::default()).map_err(|e| e.to_string())?;
    let mut harvested = 0;
    let start = Instant::now();
    for piece in data.chunks(64 * 1024) {
        let mut rest = piece;
        while !rest.is_empty() {
            let used = screen.feed(rest);
            rest = &rest[used..];
            harvested += screen.take_scrolled_rows().rows.len();
            drop(screen.take_replies());
        }
    }
    let seconds = start.elapsed().as_secs_f64();
    Ok((mib(data.len() as f64) / seconds, harvested))
}

fn bench_backend<S: VtScreen>(name: &str, ascii: &[u8], sgr: &[u8]) -> Result<(), String> {
    println!("backend: {name}");

    // 1. Many lightweight instances (spec §12.1): 1,000 screens of 80x24.
    let heap_before = live();
    let process_before = process_memory();
    let start = Instant::now();
    let mut screens = Vec::with_capacity(1000);
    for _ in 0..1000 {
        screens.push(S::new(80, 24, ScreenOptions::default()).map_err(|e| e.to_string())?);
    }
    let created = start.elapsed();
    println!(
        "  create 1,000 screens of 80x24: {:.2} ms total, {:.1} us each",
        created.as_secs_f64() * 1e3,
        created.as_secs_f64() * 1e6 / 1000.0
    );
    report_memory("1,000 idle screens", heap_before, process_before);
    for screen in &mut screens {
        screen.feed_all(b"$ echo hello\r\nhello\r\n");
    }
    report_memory("1,000 screens after two lines each", heap_before, process_before);
    for screen in &mut screens {
        for _ in 0..40 {
            screen.feed_all(b"a line that scrolls off the top of the screen\r\n");
        }
        drop(screen.take_scrolled_rows());
    }
    report_memory("1,000 screens after 40 more lines each (scrolled)", heap_before, process_before);
    drop(screens);
    report_memory("after dropping them", heap_before, process_before);

    // 2. Throughput.
    let (speed, rows) = throughput::<S>(ascii)?;
    println!(
        "  plain ASCII lines, {:.0} MiB: {speed:.1} MiB/s ({rows} rows harvested)",
        mib(ascii.len() as f64)
    );
    let (speed, rows) = throughput::<S>(sgr)?;
    println!(
        "  SGR-heavy lines, {:.0} MiB: {speed:.1} MiB/s ({rows} rows harvested)",
        mib(sgr.len() as f64)
    );

    // 3. Memory growth of one screen after 100,000 lines with harvesting.
    let mut screen = S::new(80, 24, ScreenOptions::default()).map_err(|e| e.to_string())?;
    screen.feed_all(b"warm up\r\n");
    let heap_before = live();
    let process_before = process_memory();
    let mut harvested = 0;
    let mut line = String::new();
    for index in 0..100_000 {
        use std::fmt::Write as _;
        line.clear();
        // Writing to a String cannot fail.
        let _ = write!(line, "line {index:06} of the sustained output test, 80 columns wide\r\n");
        screen.feed_all(line.as_bytes());
        if index % 64 == 63 {
            harvested += screen.take_scrolled_rows().rows.len();
        }
    }
    harvested += screen.take_scrolled_rows().rows.len();
    println!("  100,000 lines through one screen: {harvested} rows harvested");
    report_memory("growth after 100,000 lines", heap_before, process_before);
    Ok(())
}

fn main() -> Result<(), String> {
    let megabytes = std::env::args().nth(1).and_then(|arg| arg.parse().ok()).unwrap_or(64);
    let profile = if cfg!(debug_assertions) { "debug assertions on" } else { "optimized" };
    println!("vt_bench: {megabytes} MiB of plain ASCII, build with {profile}");

    let ascii = ascii_lines(megabytes);
    let sgr = sgr_lines((megabytes / 4).max(1));

    // The marker scanner alone, which sits in front of every backend (spec §5.3).
    for (label, data) in [("plain ASCII", &ascii), ("SGR-heavy", &sgr)] {
        let mut scanner = MarkerScanner::default();
        let start = Instant::now();
        let mut vt_bytes = 0usize;
        for piece in data.chunks(64 * 1024) {
            for chunk in scanner.feed(piece) {
                if let Chunk::Vt(bytes) = chunk {
                    vt_bytes += bytes.len();
                }
            }
        }
        let seconds = start.elapsed().as_secs_f64();
        println!(
            "scanner alone, {label}: {:.0} MiB/s ({vt_bytes} VT bytes)",
            mib(data.len() as f64) / seconds
        );
    }

    #[cfg(feature = "alacritty")]
    bench_backend::<console_terminal::AlacrittyScreen>("alacritty_terminal 0.26.0", &ascii, &sgr)?;
    #[cfg(feature = "ghostty")]
    bench_backend::<console_terminal::GhosttyScreen>("libghostty-vt 1.0.1", &ascii, &sgr)?;
    Ok(())
}

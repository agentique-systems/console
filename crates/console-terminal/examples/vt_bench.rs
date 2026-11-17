//! Measurements for Spike V (spec §19.2): both emulator libraries through the same adapter API
//! ([`Emulator`]), on the same inputs.
//!
//! ```text
//! pwsh scripts/cargo-slot.ps1 run -p console-terminal --features ghostty --example vt_bench [MiB]
//! ```
//!
//! `MiB` is the size of the plain-text input (default 32); the SGR-heavy and the TUI inputs are
//! half of it. Numbers depend on the build profile, which the output names; throughput taken on
//! a shared desktop machine is indicative only.
//!
//! Memory is reported three ways, because the libraries allocate differently:
//!
//! * **Rust heap**: a counting global allocator. It sees everything `alacritty_terminal` and the
//!   adapter allocate, and nothing libghostty-vt allocates (its own allocator).
//! * **libghostty-vt pages**: what the library reports for its screens
//!   (`GHOSTTY_TERMINAL_DATA_MEMORY_USAGE`).
//! * **Process resident memory**: `/proc/self/status` (`VmRSS`) on Linux, the `tasklist`
//!   working set on Windows; it covers every allocator.

use std::alloc::{GlobalAlloc, Layout, System};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use console_terminal::{Emulator, OutputEvent, ScreenOptions, VtScreen};

/// Counts live heap bytes of the Rust allocator.
struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every method forwards to `System` with the caller's arguments unchanged and only
// adds bookkeeping, so the `GlobalAlloc` contract is upheld by `System`.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller upholds the contract of `GlobalAlloc::alloc`.
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            LIVE.fetch_add(layout.size(), Ordering::Relaxed);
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
            LIVE.fetch_add(new_size, Ordering::Relaxed);
        }
        new_pointer
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn heap() -> usize {
    LIVE.load(Ordering::Relaxed)
}

/// Resident memory of this process in bytes, if the platform offers it without extra tools.
fn resident() -> Option<u64> {
    match std::env::consts::OS {
        "linux" => {
            let status = std::fs::read_to_string("/proc/self/status").ok()?;
            let line = status.lines().find(|line| line.starts_with("VmRSS:"))?;
            let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
            Some(kib * 1024)
        }
        "windows" => {
            // `tasklist` ships with Windows; "Mem Usage" is the working set in KiB.
            let system = std::env::var_os("SystemRoot")?;
            let tool = std::path::Path::new(&system).join("System32").join("tasklist.exe");
            let filter = format!("PID eq {}", std::process::id());
            let output = std::process::Command::new(tool)
                .args(["/FI", &filter, "/FO", "CSV", "/NH"])
                .output()
                .ok()?;
            let text = String::from_utf8_lossy(&output.stdout);
            let field = text.trim().rsplit("\",\"").next()?;
            let digits: String = field.chars().filter(char::is_ascii_digit).collect();
            Some(digits.parse::<u64>().ok()? * 1024)
        }
        _ => None,
    }
}

fn mib(bytes: f64) -> f64 {
    bytes / (1024.0 * 1024.0)
}

fn kib(bytes: f64) -> f64 {
    bytes / 1024.0
}

/// `megabytes` of 78 printable characters per line plus CR LF.
fn plain_lines(megabytes: usize) -> Vec<u8> {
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
    let mut text = String::new();
    while data.len() < target {
        text.clear();
        for word in 0..8 {
            let color = (line * 7 + word * 13) % 256;
            // Writing to a String cannot fail.
            let _ = match word % 4 {
                0 => write!(text, "\x1b[38;5;{color}mword{word}\x1b[0m "),
                1 => write!(text, "\x1b[1;3{}mbold{word}\x1b[22;39m ", color % 8),
                2 => write!(text, "\x1b[38;2;{color};{};90mrgb{word}\x1b[m ", 255 - color),
                _ => write!(text, "\x1b[4;48;5;{color}mline{word}\x1b[0m "),
            };
        }
        text.push_str("\r\n");
        data.extend_from_slice(text.as_bytes());
        line += 1;
    }
    data
}

/// Full-screen frames of a cursor-addressed program on the alternate screen (like `htop`):
/// every row is positioned with CUP and drawn in a few colours; frames are bracketed by
/// synchronized-output marks.
fn tui_frames(megabytes: usize, cols: usize, rows: usize) -> Vec<u8> {
    let target = megabytes * 1024 * 1024;
    let mut data = b"\x1b[?1049h\x1b[?25l".to_vec();
    let mut frame = 0usize;
    let mut text = String::new();
    while data.len() < target {
        text.clear();
        text.push_str("\x1b[?2026h");
        for row in 0..rows {
            let _ = write!(text, "\x1b[{};1H", row + 1);
            let bar = (frame * 3 + row * 7) % (cols - 20);
            let _ = write!(
                text,
                "\x1b[1;3{}m{:>4}\x1b[0m \x1b[42m{}\x1b[0m{} {:>5.1}%",
                row % 8,
                row * 17 + frame % 100,
                " ".repeat(bar),
                " ".repeat(cols - 20 - bar),
                (frame + row) as f64 / 10.0 % 100.0
            );
            text.push_str("\x1b[K");
        }
        text.push_str("\x1b[?2026l");
        data.extend_from_slice(text.as_bytes());
        frame += 1;
    }
    data.extend_from_slice(b"\x1b[?25h\x1b[?1049l");
    data
}

/// Feeds `data` in 64 KiB writes the way a session host does (feed, take output, take
/// replies) and returns MiB/s and the number of output lines.
fn throughput<S: VtScreen>(data: &[u8], cols: u16, rows: u16) -> Result<(f64, usize), String> {
    let mut emulator: Emulator<S> =
        Emulator::new(cols, rows, ScreenOptions::default()).map_err(|e| e.to_string())?;
    let mut lines = 0;
    let start = Instant::now();
    for write in data.chunks(64 * 1024) {
        let mut rest = write;
        while !rest.is_empty() {
            let used = emulator.feed(rest);
            rest = &rest[used..];
            lines += emulator
                .take_output()
                .iter()
                .filter(|event| matches!(event, OutputEvent::Line(_)))
                .count();
            drop(emulator.take_replies());
        }
    }
    lines += emulator.finish_run().len();
    let seconds = start.elapsed().as_secs_f64();
    Ok((mib(data.len() as f64) / seconds, lines))
}

/// Diagnostic: the same input through the library backend alone (`VtScreen::feed` and
/// `take_scrolled_rows`, rows converted but not joined into output lines), in MiB/s.
fn backend_throughput<S: VtScreen>(data: &[u8], cols: u16, rows: u16) -> Result<f64, String> {
    let mut screen = S::new(cols, rows, ScreenOptions::default()).map_err(|e| e.to_string())?;
    let mut scrolled = 0usize;
    let start = Instant::now();
    for write in data.chunks(64 * 1024) {
        let mut rest = write;
        while !rest.is_empty() {
            let used = screen.feed(rest);
            rest = &rest[used..];
            scrolled += screen.take_scrolled_rows().rows.len();
            drop(screen.take_replies());
        }
    }
    let seconds = start.elapsed().as_secs_f64();
    std::hint::black_box(scrolled);
    Ok(mib(data.len() as f64) / seconds)
}

/// Mean time of a full screen update and of an update after one changed row.
fn screen_update_cost<S: VtScreen>(cols: u16, rows: u16) -> Result<(f64, f64), String> {
    let mut emulator: Emulator<S> =
        Emulator::new(cols, rows, ScreenOptions::default()).map_err(|e| e.to_string())?;
    let line = "x".repeat(usize::from(cols) - 1);
    for row in 0..rows {
        emulator.feed_all(format!("\x1b[{};1H\x1b[3{}m{line}", row + 1, row % 8).as_bytes());
    }
    const ROUNDS: u32 = 200;
    let start = Instant::now();
    for round in 0..ROUNDS {
        emulator.resize(cols, rows + (round % 2) as u16);
        drop(emulator.take_output());
        drop(emulator.take_screen_update());
    }
    let full = start.elapsed().as_secs_f64() / f64::from(ROUNDS);
    emulator.resize(cols, rows);
    drop(emulator.take_screen_update());
    let start = Instant::now();
    for round in 0..ROUNDS {
        let row = round % u32::from(rows) + 1;
        emulator.feed_all(format!("\x1b[{row};1H{}", round % 10).as_bytes());
        drop(emulator.take_screen_update());
    }
    let partial = start.elapsed().as_secs_f64() / f64::from(ROUNDS);
    Ok((full, partial))
}

/// Memory of `count` idle emulators of one size.
fn idle_memory<S: VtScreen>(
    cols: u16,
    rows: u16,
    count: usize,
    library: impl Fn(&Emulator<S>) -> Option<(u64, u64)>,
) -> Result<(), String> {
    let heap_before = heap();
    let resident_before = resident();
    let start = Instant::now();
    let mut emulators = Vec::with_capacity(count);
    for _ in 0..count {
        let emulator: Emulator<S> =
            Emulator::new(cols, rows, ScreenOptions::default()).map_err(|e| e.to_string())?;
        emulators.push(emulator);
    }
    let created = start.elapsed().as_secs_f64();
    let per = |bytes: f64| kib(bytes / count as f64);
    let mut line = format!(
        "  {count} idle {cols}x{rows}: create {:.1} us each; Rust heap {:.1} KiB each",
        created * 1e6 / count as f64,
        per(heap() as f64 - heap_before as f64)
    );
    if let Some((virtual_bytes, resident_bytes)) = library(&emulators[0]) {
        let _ = write!(
            line,
            "; library pages {:.1} KiB virtual, {:.1} KiB resident each",
            kib(virtual_bytes as f64),
            kib(resident_bytes as f64)
        );
    }
    if let (Some(before), Some(after)) = (resident_before, resident()) {
        let _ =
            write!(line, "; process resident {:.1} KiB each", per(after as f64 - before as f64));
    }
    println!("{line}");

    // The same emulators after a short command each (output that scrolled off and was taken).
    for emulator in &mut emulators {
        for index in 0..u32::from(rows) * 2 {
            emulator.feed_all(format!("line {index} of a short command's output\r\n").as_bytes());
        }
        drop(emulator.take_output());
    }
    let mut line = format!(
        "  ... after {} lines each: Rust heap {:.1} KiB each",
        u32::from(rows) * 2,
        per(heap() as f64 - heap_before as f64)
    );
    if let Some((virtual_bytes, resident_bytes)) = library(&emulators[0]) {
        let _ = write!(
            line,
            "; library pages {:.1} KiB virtual, {:.1} KiB resident each",
            kib(virtual_bytes as f64),
            kib(resident_bytes as f64)
        );
    }
    if let (Some(before), Some(after)) = (resident_before, resident()) {
        let _ =
            write!(line, "; process resident {:.1} KiB each", per(after as f64 - before as f64));
    }
    println!("{line}");
    Ok(())
}

fn bench<S: VtScreen>(
    name: &str,
    inputs: &[(&str, &[u8], u16, u16)],
    library: impl Fn(&Emulator<S>) -> Option<(u64, u64)> + Copy,
) -> Result<(), String> {
    println!("library: {name}");
    idle_memory::<S>(80, 24, 200, library)?;
    idle_memory::<S>(200, 50, 200, library)?;
    for (label, data, cols, rows) in inputs {
        let (speed, lines) = throughput::<S>(data, *cols, *rows)?;
        println!(
            "  {label}, {:.0} MiB at {cols}x{rows}: {speed:.1} MiB/s ({lines} output lines)",
            mib(data.len() as f64)
        );
    }
    let (label, data, cols, rows) = inputs[0];
    println!(
        "  diagnostic: {label} through the library backend alone (no output lines): {:.1} MiB/s",
        backend_throughput::<S>(data, cols, rows)?
    );
    for (cols, rows) in [(80, 24), (200, 50)] {
        let (full, partial) = screen_update_cost::<S>(cols, rows)?;
        println!(
            "  screen update {cols}x{rows}: full {:.1} us, one changed row {:.1} us",
            full * 1e6,
            partial * 1e6
        );
    }
    Ok(())
}

/// Profiling: only the SGR-heavy input on libghostty-vt, `rounds` times (`cargo xtask vt
/// --profile-sgr` runs this under `perf` or callgrind).
#[cfg(feature = "ghostty")]
fn profile_sgr(sgr: &[u8], rounds: u32) -> Result<(), String> {
    for _ in 0..rounds {
        let (speed, lines) = throughput::<console_terminal::GhosttyScreen>(sgr, 80, 24)?;
        println!("  SGR-heavy lines on libghostty-vt: {speed:.1} MiB/s ({lines} output lines)");
    }
    Ok(())
}

#[cfg(not(feature = "ghostty"))]
fn profile_sgr(_sgr: &[u8], _rounds: u32) -> Result<(), String> {
    Err("the SGR profile needs the `ghostty` feature".to_owned())
}

/// `vt_bench [MiB] [sgr [rounds]]`: every measurement with `MiB` of plain text (default 32) and
/// half as much of the other inputs; with `sgr`, only the SGR-heavy input on libghostty-vt.
fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let megabytes = args.next().and_then(|arg| arg.parse().ok()).unwrap_or(32);
    let only = args.next();
    let rounds = args.next().and_then(|arg| arg.parse().ok()).unwrap_or(1);
    println!(
        "vt_bench: debug assertions {}, {} {}",
        if cfg!(debug_assertions) { "on" } else { "off" },
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    let sgr = sgr_lines((megabytes / 2).max(1));
    match only.as_deref() {
        None => {}
        Some("sgr") => return profile_sgr(&sgr, rounds),
        Some(other) => return Err(format!("unknown selection {other:?} (only `sgr`)")),
    }
    let plain = plain_lines(megabytes);
    let tui = tui_frames((megabytes / 2).max(1), 120, 40);
    // The same plain text on the alternate screen: rows scroll off without becoming output, so
    // this measures the library's parser and screen alone, without the output path.
    let mut alt_plain = b"\x1b[?1049h".to_vec();
    alt_plain.extend_from_slice(&plain);
    let inputs: [(&str, &[u8], u16, u16); 4] = [
        ("plain text lines", &plain, 80, 24),
        ("SGR-heavy lines", &sgr, 80, 24),
        ("cursor-addressed TUI frames", &tui, 120, 40),
        ("plain text lines on the alternate screen (no output)", &alt_plain, 80, 24),
    ];

    #[cfg(feature = "alacritty")]
    bench::<console_terminal::AlacrittyScreen>("alacritty_terminal 0.26.0", &inputs, |_| None)?;
    #[cfg(feature = "ghostty")]
    bench::<console_terminal::GhosttyScreen>("libghostty-vt 1.0.1", &inputs, |emulator| {
        emulator.screen().library_memory().map(|m| (m.virtual_bytes, m.resident_bytes))
    })?;
    Ok(())
}

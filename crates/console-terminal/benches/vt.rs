//! Emulator throughput of the adapter over the chosen VT library (spec §5.6, §5.7; the
//! library's part of M-08 "output flood ≥ 50 MB/s"), under the driver of
//! `console_benchmarks::suite`.
//!
//! Inputs, fed in 64 KiB writes the way a session host feeds them (feed, take output, take
//! replies), through [`DefaultEmulator`] (the library the build selects, spec §5.7):
//!
//! * `vt.throughput.plain`: 78-column printable lines on an 80x24 screen;
//! * `vt.throughput.sgr`: lines of eight coloured words each, like compiler output;
//! * `vt.throughput.tui`: full-screen frames of a cursor-addressed program on the alternate
//!   screen, 120x40, bracketed by synchronized-output marks (like `htop`).
//!
//! ```text
//! cargo xtask bench --os linux-arm64 --metric vt
//! ```

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use console_benchmarks::suite::{self, Ctx, Group, slowdown, spin};
use console_benchmarks::{BenchResult, Direction, Statistic, Summary};
use console_terminal::{DefaultEmulator, OutputEvent, ScreenOptions};

/// Fixed sizes: never calibrated at run time.
const PLAIN_MIB: usize = 32;
const OTHER_MIB: usize = 16;
const SAMPLES: usize = 5;
const REPEATS: usize = 3;
const WRITE_LEN: usize = 64 * 1024;

fn metrics() -> Vec<&'static str> {
    vec!["vt.throughput.plain", "vt.throughput.sgr", "vt.throughput.tui"]
}

/// `megabytes` of 78 printable characters per line plus CR LF.
fn plain_lines(megabytes: usize) -> Vec<u8> {
    let target = megabytes * 1024 * 1024;
    let mut data = Vec::with_capacity(target + 80);
    let mut line = 0usize;
    while data.len() < target {
        for column in 0..78 {
            data.push(b' ' + u8::try_from((line + column) % 95).unwrap_or(0));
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

/// Full-screen frames of a cursor-addressed program on the alternate screen: every row is
/// positioned with CUP and drawn in a few colours; frames are bracketed by synchronized-output
/// marks.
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

/// Feeds `data` through a new emulator in 64 KiB writes; returns the time taken and the
/// number of output lines it produced.
fn feed(data: &[u8], cols: u16, rows: u16, slow: Option<u64>) -> Result<(Duration, usize), String> {
    let mut emulator =
        DefaultEmulator::new(cols, rows, ScreenOptions::default()).map_err(|e| e.to_string())?;
    let mut lines = 0;
    let start = Instant::now();
    for write in data.chunks(WRITE_LEN) {
        let mut rest = write;
        while !rest.is_empty() {
            let used = emulator.feed(rest);
            if used == 0 {
                return Err("the emulator took no input".to_owned());
            }
            rest = &rest[used..];
            lines += emulator
                .take_output()
                .iter()
                .filter(|event| matches!(event, OutputEvent::Line(_)))
                .count();
            drop(emulator.take_replies());
        }
        if let Some(ns) = slow {
            spin(ns);
        }
    }
    lines += emulator.finish_run().len();
    Ok((start.elapsed(), lines))
}

/// One dataset: the metric it measures and the screen it is fed to.
struct Input {
    id: &'static str,
    name: &'static str,
    dataset: &'static str,
    data: Vec<u8>,
    size: (u16, u16),
}

fn run(ctx: &Ctx<'_>) -> Result<Vec<BenchResult>, String> {
    let inputs = [
        Input {
            id: "vt.throughput.plain",
            name: "plain text lines",
            dataset: "78-column printable lines, CR LF, 80x24",
            data: plain_lines(PLAIN_MIB),
            size: (80, 24),
        },
        Input {
            id: "vt.throughput.sgr",
            name: "SGR-heavy lines",
            dataset: "lines of eight words with 256-colour, 24-bit, bold and underline SGR, 80x24",
            data: sgr_lines(OTHER_MIB),
            size: (80, 24),
        },
        Input {
            id: "vt.throughput.tui",
            name: "TUI frames",
            dataset: "cursor-addressed full-screen frames on the alternate screen, 120x40, DEC 2026",
            data: tui_frames(OTHER_MIB, 120, 40),
            size: (120, 40),
        },
    ];
    let mut results = Vec::new();
    for Input { id, name, dataset, data, size: (cols, rows) } in inputs {
        let slow = slowdown(id);
        // One untimed pass: the first feed of a new process is not representative.
        feed(&data, cols, rows, None)?;
        let mut repeats = Vec::with_capacity(REPEATS);
        let mut lines = 0;
        for _ in 0..REPEATS {
            let mut rates = Vec::with_capacity(SAMPLES);
            for _ in 0..SAMPLES {
                let (elapsed, produced) = feed(&data, cols, rows, slow)?;
                lines = produced;
                rates.push(data.len() as f64 / (1024.0 * 1024.0) / elapsed.as_secs_f64());
            }
            repeats.push(Summary::from_values(&rates));
        }
        let mut conditions = BTreeMap::new();
        let mut put = |k: &str, v: String| {
            conditions.insert(k.to_owned(), v);
        };
        put("dataset", format!("{name}: {dataset}; {} MiB", data.len() / (1024 * 1024)));
        put("backend", std::any::type_name::<console_terminal::DefaultScreen>().to_owned());
        put("writes", format!("{} KiB, as a session host feeds them", WRITE_LEN / 1024));
        put("output_lines", lines.to_string());
        put("samples", format!("{SAMPLES} per repeat, one pass over the dataset each"));
        put("repeats", REPEATS.to_string());
        put("timer", "std::time::Instant, per pass".to_owned());
        put(
            "includes",
            "feed, output lines and replies taken after every feed, final flush".to_owned(),
        );
        put("excludes", "the PTY, the daemon, rendering".to_owned());
        results.push(ctx.result(
            id,
            "MiB/s",
            Direction::HigherIsBetter,
            Statistic::P50,
            1,
            repeats,
            conditions,
        ));
    }
    Ok(results)
}

fn main() -> ExitCode {
    suite::main("vt", &[Group { name: "emulator throughput", metrics, run }])
}

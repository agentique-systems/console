//! Percentile measurement of the local IPC endpoint (spec §6.5 "Transport"; the transport's
//! share of M-03 and M-05, spec §2.4).
//!
//! An in-process stand-in daemon (a Tokio listener on a unique channel, on its own threads)
//! and a client on this thread exchange real frames through the product transport:
//!
//! * `M-03.ipc.ping.{blocking,async}` — `PingRequest` → `PingResponse`;
//! * `M-03.ipc.echo.blocking` — a 1-byte `SessionInputRequest` → a one-row `DocumentDelta`;
//! * `M-05.ipc.connect.blocking` — connect + `Hello` → `HelloAck` on a new connection;
//! * `ipc.stream.<size>.{frame,throughput}` — a stream of `DocumentDelta` frames of 16,
//!   64, 256 KiB and 1 MiB, server → client (64 KiB also with the Tokio client).
//!
//! Each latency is printed as a fraction of its budget. **Not included:** PTY, VT parsing,
//! rendering, a second process; see `console_benchmarks::ipc`. The numbers are not M-03 or
//! M-05 themselves, and the target never judges them: it fails only when the measurement
//! itself fails.
//!
//! ```text
//! pwsh scripts/cargo-slot.ps1 bench -p console-benchmarks --bench ipc_roundtrip -- \
//!     [--out <dir>] [--run-id <id>] [--condition load="..."]
//! ```

use std::process::ExitCode;
use std::time::Instant;

use console_benchmarks::cli::{SUITE_USAGE, SuiteArgs};
use console_benchmarks::ipc::{IpcSuiteConfig, SERVER_WORKERS, budget_of, run_suite};
use console_benchmarks::report::{machine_text, result_text, write_results};
use console_benchmarks::{BenchResult, MachineInfo};

fn main() -> ExitCode {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    if raw.iter().any(|a| a == "--help" || a == "-h") {
        println!("{SUITE_USAGE}");
        return ExitCode::SUCCESS;
    }
    let args = match SuiteArgs::parse(raw) {
        Ok(args) => args,
        Err(e) => {
            eprintln!("ipc_roundtrip: {e}\n{SUITE_USAGE}");
            return ExitCode::from(2);
        }
    };

    let mut config = if args.bench_mode { IpcSuiteConfig::full() } else { IpcSuiteConfig::smoke() };
    config.extra_conditions = args.conditions.clone();
    if !args.bench_mode {
        println!("ipc_roundtrip: no --bench flag: smoke run, nothing is written");
    }

    // Collected before the measurement so that its own cost is not part of any sample.
    let machine = MachineInfo::collect();
    println!("{}", machine_text(&machine));
    println!(
        "setup:   one process; client on the main thread; stand-in daemon on a Tokio runtime \
         with {SERVER_WORKERS} workers; no PTY, no VT, no rendering"
    );

    let started = Instant::now();
    let results = match run_suite(&config, &machine) {
        Ok(results) => results,
        Err(e) => {
            eprintln!("ipc_roundtrip: FAILED: {e}");
            return ExitCode::from(1);
        }
    };
    println!(
        "suite time: {:.1} s (time box {} s)",
        started.elapsed().as_secs_f64(),
        config.time_box.as_secs()
    );
    println!();

    for result in &results {
        print_result(result);
    }
    print_streams(&results);

    let mut ok = true;
    if args.bench_mode {
        ok &= write_results("ipc_roundtrip", &args.out, &args.run_id, &results);
    }
    if ok { ExitCode::SUCCESS } else { ExitCode::from(1) }
}

fn print_result(r: &BenchResult) {
    print!("{}", result_text(r));
    if let Some((budget, budget_ns)) = budget_of(&r.metric) {
        let p95: Vec<String> = r
            .repeats
            .iter()
            .map(|s| format!("{:.1} us = {:.3} %", s.p95 / 1e3, s.p95 / budget_ns * 100.0))
            .collect();
        println!("  p95 per repeat against {budget}: {}", p95.join("; "));
        println!("  transport share only: this is not a measurement of the metric itself");
    }
    println!();
}

/// The stream sizes as one table (selected repeats).
fn print_streams(results: &[BenchResult]) {
    println!("stream of DocumentDelta frames, server -> client (selected repeats):");
    println!(
        "  {:<14} {:>9} {:>13} {:>13} {:>13} {:>11} {:>11}",
        "stream", "frame B", "p50 us/frame", "p95 us/frame", "p99 us/frame", "MB/s p50", "MB/s min"
    );
    for frame in results.iter().filter(|r| r.metric.ends_with(".frame")) {
        let stem = frame.metric.trim_end_matches(".frame");
        let Some(rate) = results.iter().find(|r| r.metric == format!("{stem}.throughput")) else {
            continue;
        };
        println!(
            "  {:<14} {:>9} {:>13.1} {:>13.1} {:>13.1} {:>11.0} {:>11.0}",
            stem.trim_start_matches("ipc.stream."),
            frame.conditions.get("frame_bytes").map_or("?", String::as_str),
            frame.summary.p50 / 1e3,
            frame.summary.p95 / 1e3,
            frame.summary.p99 / 1e3,
            rate.summary.p50,
            rate.summary.min
        );
    }
    println!();
}

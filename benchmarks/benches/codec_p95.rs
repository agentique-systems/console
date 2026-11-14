//! Percentile measurement of the codec against the M-03 budget (spec §2.4: daemon hop p95
//! ≤ 1 ms; §6.5 "Framing and encoding"; §20 question 5), and the frame-size sweep behind
//! `console_protocol::STREAM_FRAME_TARGET_LEN`.
//!
//! Criterion (`--bench codec`) reports means. This target records every sample with
//! `LatencyRecorder`, prints p50/p95/p99 for each repeat, writes one result file per metric,
//! and fails when the headline p95 of any repeat exceeds the budget.
//!
//! ```text
//! pwsh scripts/cargo-slot.ps1 bench -p console-benchmarks --bench codec_p95 -- \
//!     [--out <dir>] [--run-id <id>] [--condition load="..."]
//! ```
//!
//! Pipe I/O is **not** measured here; see `--bench ipc_roundtrip`. A run never writes into
//! the repository; `bench-compare --save-baseline` stores a run as the baseline.

use std::process::ExitCode;
use std::time::Instant;

use console_benchmarks::cli::{SUITE_USAGE, SuiteArgs};
use console_benchmarks::codec::{
    HEADLINE_METRIC, M03_BUDGET_NS, SWEEP_SIZES, SuiteConfig, TimerFacts, UNIT_NS_PER_MSG,
    run_suite,
};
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
            eprintln!("codec_p95: {e}\n{SUITE_USAGE}");
            return ExitCode::from(2);
        }
    };

    let mut config = if args.bench_mode { SuiteConfig::full() } else { SuiteConfig::smoke() };
    config.extra_conditions = args.conditions.clone();
    if !args.bench_mode {
        println!("codec_p95: no --bench flag: smoke run, nothing is written");
    }

    // Collected before the measurement so that its own cost is not part of any sample.
    let machine = MachineInfo::collect();
    println!("{}", machine_text(&machine));

    let timer = TimerFacts::measure();
    println!(
        "timer:   std::time::Instant, step {} ns, start/elapsed pair costs {:.1} ns (not subtracted)",
        timer.step_ns, timer.overhead_ns
    );
    // Every decode builds and moves one of these, whatever the message carried; the size is
    // set by the largest `oneof` arm of the schema.
    println!(
        "types:   ServerFrame is {} bytes in memory, ClientFrame {} bytes",
        std::mem::size_of::<console_protocol::pb::ServerFrame>(),
        std::mem::size_of::<console_protocol::pb::ClientFrame>()
    );

    let started = Instant::now();
    let results = match run_suite(&config, &machine) {
        Ok(results) => results,
        Err(e) => {
            eprintln!("codec_p95: FAILED: {e}");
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
    print_sweep(&results);

    let mut ok = match results.iter().find(|r| r.metric == HEADLINE_METRIC) {
        Some(headline) => print_budget(headline),
        None => {
            eprintln!("codec_p95: the suite produced no {HEADLINE_METRIC} result");
            false
        }
    };

    if args.bench_mode {
        ok &= write_results("codec_p95", &args.out, &args.run_id, &results);
    }
    if ok { ExitCode::SUCCESS } else { ExitCode::from(1) }
}

fn print_result(r: &BenchResult) {
    print!("{}", result_text(r));
    // Frame bytes per second at the median per-message time, for the latency metrics.
    if r.unit == UNIT_NS_PER_MSG
        && r.summary.p50 > 0.0
        && let Some(Ok(bytes)) = r.conditions.get("frame_bytes").map(|b| b.parse::<f64>())
    {
        let rate = bytes / r.summary.p50 * 1e3;
        println!("  at p50: {rate:.0} MB/s (10^6 bytes of frame data per second)");
    }
    println!();
}

/// The frame-size sweep as one table: per-frame encode and decode time of the selected
/// repeat, their sum against the M-03 budget, and the cost per KiB.
fn print_sweep(results: &[BenchResult]) {
    println!("frame-size sweep (selected repeat; one frame per sample; codec only, no pipe):");
    println!(
        "  {:<7} {:>9} {:>11} {:>11} {:>11} {:>11} {:>14} {:>12}",
        "size",
        "frame B",
        "enc p50 us",
        "enc p95 us",
        "dec p50 us",
        "dec p95 us",
        "enc+dec p95",
        "ns/KiB p50"
    );
    for (name, _) in SWEEP_SIZES {
        let find = |operation: &str| {
            results.iter().find(|r| r.metric == format!("M-03.codec.{operation}.{name}"))
        };
        let (Some(encode), Some(decode)) = (find("encode"), find("decode")) else { continue };
        let bytes: f64 =
            encode.conditions.get("frame_bytes").and_then(|b| b.parse().ok()).unwrap_or(0.0);
        let both_p95 = encode.summary.p95 + decode.summary.p95;
        let both_p50 = encode.summary.p50 + decode.summary.p50;
        println!(
            "  {:<7} {:>9.0} {:>11.1} {:>11.1} {:>11.1} {:>11.1} {:>8.1} % M-03 {:>12.0}",
            name,
            bytes,
            encode.summary.p50 / 1e3,
            encode.summary.p95 / 1e3,
            decode.summary.p50 / 1e3,
            decode.summary.p95 / 1e3,
            both_p95 / M03_BUDGET_NS * 100.0,
            if bytes > 0.0 { both_p50 / (bytes / 1024.0) } else { 0.0 }
        );
    }
    println!();
}

/// Prints the headline against the M-03 budget; false when any repeat exceeds it.
fn print_budget(headline: &BenchResult) -> bool {
    println!(
        "M-03 budget (spec 2.4): daemon hop p95 <= {:.0} ns. Codec only; pipe I/O NOT included.",
        M03_BUDGET_NS
    );
    let mut ok = true;
    for (i, repeat) in headline.repeats.iter().enumerate() {
        let within = repeat.p95 <= M03_BUDGET_NS;
        ok &= within;
        println!(
            "  repeat {}: p95 {:.0} ns = {:.3} % of the budget; p99 {:.0} ns = {:.3} %; max {:.0} ns = {:.2} %  {}",
            i + 1,
            repeat.p95,
            repeat.p95 / M03_BUDGET_NS * 100.0,
            repeat.p99,
            repeat.p99 / M03_BUDGET_NS * 100.0,
            repeat.max,
            repeat.max / M03_BUDGET_NS * 100.0,
            if within { "within budget" } else { "OVER BUDGET" }
        );
    }
    println!();
    ok
}

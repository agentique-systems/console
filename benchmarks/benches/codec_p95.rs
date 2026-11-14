//! Percentile measurement of the codec against the M-03 budget (spec §2.4: daemon hop p95
//! ≤ 1 ms; §6.5 "Framing and encoding"; §20 question 5).
//!
//! Criterion (`--bench codec`) reports means. This target records every sample with
//! `LatencyRecorder`, prints p50/p95/p99 for each repeat, writes one result file per metric,
//! and fails when the headline p95 of any repeat exceeds the budget.
//!
//! ```text
//! pwsh scripts/cargo-slot.ps1 bench -p console-benchmarks --bench codec_p95 -- \
//!     [--out <dir>] [--save-baseline] [--condition machine_shared="..."]
//! ```
//!
//! Pipe I/O is **not** measured here; see `console_benchmarks::codec`.

use std::process::ExitCode;
use std::time::Instant;

use console_benchmarks::cli::{SUITE_USAGE, SuiteArgs};
use console_benchmarks::codec::{
    HEADLINE_METRIC, M03_BUDGET_NS, SuiteConfig, TimerFacts, UNIT_NS_PER_MSG, run_suite,
};
use console_benchmarks::{BenchResult, MachineInfo, Summary, write_result};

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
    print_machine(&machine);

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

    let mut ok = match results.iter().find(|r| r.metric == HEADLINE_METRIC) {
        Some(headline) => print_budget(headline),
        None => {
            eprintln!("codec_p95: the suite produced no {HEADLINE_METRIC} result");
            false
        }
    };

    if args.bench_mode {
        for result in &results {
            match write_result(&args.out, result) {
                Ok(path) => println!("wrote {}", path.display()),
                Err(e) => {
                    eprintln!("codec_p95: cannot write {}: {e}", result.metric);
                    ok = false;
                }
            }
        }
        if args.save_baseline {
            println!("stored as baselines; review the diff before committing");
        }
    }
    if ok { ExitCode::SUCCESS } else { ExitCode::from(1) }
}

fn print_machine(m: &MachineInfo) {
    println!("machine: {} ({}), {}", m.os, m.os_build, m.arch);
    println!(
        "         {}, {} logical cores, {:.1} GiB RAM",
        m.cpu_model,
        m.logical_cores,
        m.ram_bytes as f64 / (1u64 << 30) as f64
    );
    println!(
        "         {}, profile {} (opt-level {}, codegen-units {}, debug assertions {}), commit {}{}",
        m.rustc,
        m.profile,
        m.opt_level,
        m.codegen_units,
        if m.debug_assertions { "on" } else { "off" },
        m.git_commit,
        match m.git_dirty {
            Some(true) => " (dirty)",
            Some(false) => "",
            None => " (dirty state unknown)",
        }
    );
    println!(
        "         real-time AV {:?}, display {:?} Hz, priority {:?}, CPU load before run {:?} %",
        m.realtime_av, m.display_hz, m.process_priority, m.cpu_load_percent
    );
    println!();
}

fn print_summary(label: &str, s: &Summary, unit: &str) {
    println!(
        "  {label:<10} n={:<7} min {:>12.1}  p50 {:>12.1}  p95 {:>12.1}  p99 {:>12.1}  max {:>12.1}  mean {:>12.1}  {unit}",
        s.count, s.min, s.p50, s.p95, s.p99, s.max, s.mean
    );
}

fn print_result(r: &BenchResult) {
    println!(
        "{}  [gate {:?}, frame {} B, batch: {}]",
        r.metric, r.gate, r.conditions["frame_bytes"], r.conditions["batch"]
    );
    for (i, repeat) in r.repeats.iter().enumerate() {
        print_summary(&format!("repeat {}", i + 1), repeat, &r.unit);
    }
    print_summary("selected", &r.summary, &r.unit);
    // Frame bytes per second at the median per-message time, for the latency metrics.
    if r.unit == UNIT_NS_PER_MSG
        && r.summary.p50 > 0.0
        && let Ok(bytes) = r.conditions["frame_bytes"].parse::<f64>()
    {
        let rate = bytes / r.summary.p50 * 1e3;
        println!("  at p50: {rate:.0} MB/s (10^6 bytes of frame data per second)");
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

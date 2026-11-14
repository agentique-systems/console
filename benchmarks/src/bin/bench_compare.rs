//! `bench-compare`: the CI regression gate for the spec §2.4 metrics (spec §14.1
//! "Performance gates"). Exits 0 when the gate passes, 1 when it fails, 2 on a usage or I/O
//! error. See `console_benchmarks::cli::GATE_USAGE`.

use std::process::ExitCode;

use console_benchmarks::cli::{GATE_USAGE, GateArgs};
use console_benchmarks::compare_dirs;

fn main() -> ExitCode {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    if raw.iter().any(|a| a == "--help" || a == "-h") {
        println!("{GATE_USAGE}");
        return ExitCode::SUCCESS;
    }
    let args = match GateArgs::parse(raw) {
        Ok(args) => args,
        Err(e) => {
            eprintln!("bench-compare: {e}\n{GATE_USAGE}");
            return ExitCode::from(2);
        }
    };

    println!("baseline: {}", args.baseline.display());
    println!("current:  {}", args.current.display());
    match compare_dirs(&args.baseline, &args.current, args.threshold, args.allow_missing) {
        Ok(report) => {
            println!("{report}");
            if report.passed() { ExitCode::SUCCESS } else { ExitCode::from(1) }
        }
        Err(e) => {
            eprintln!("bench-compare: cannot read the result directories: {e}");
            ExitCode::from(2)
        }
    }
}

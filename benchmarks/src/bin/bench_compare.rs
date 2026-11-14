//! `bench-compare`: the CI regression gate for the spec §2.4 metrics (spec §14.1
//! "Performance gates"), and the only tool that stores baselines.
//!
//! * Compare (default): exits 0 when the gate passes, 1 when it fails, 2 on a usage or I/O
//!   error.
//! * `--save-baseline --conditions quiet|shared`: exits 0 when the run was stored, 1 when a
//!   result was refused (nothing is stored then), 2 on a usage or I/O error.
//!
//! See `console_benchmarks::cli::GATE_USAGE`.

use std::process::ExitCode;

use console_benchmarks::cli::{GATE_USAGE, GateArgs, GateMode};
use console_benchmarks::{compare_dirs, save_baselines};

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
    match args.mode {
        GateMode::Compare(options) => {
            match compare_dirs(&args.baseline, &args.current, &options) {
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
        GateMode::SaveBaseline(conditions) => {
            match save_baselines(&args.current, &args.baseline, conditions) {
                Ok(report) => {
                    println!("{report}");
                    if report.saved() { ExitCode::SUCCESS } else { ExitCode::from(1) }
                }
                Err(e) => {
                    eprintln!("bench-compare: cannot store the baselines: {e}");
                    ExitCode::from(2)
                }
            }
        }
    }
}

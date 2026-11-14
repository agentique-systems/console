//! The `main` of a test executable whose scenarios may start the daemon (spec §6.7).
//!
//! `console_client`'s autostart calls `spawn_detached`, and every executable that does must
//! call `broker_helper_main` first thing in `main`. A libtest `main` cannot, so such a test
//! target sets `harness = false` and calls [`main`], which implements the part of the libtest
//! command line that `cargo test` and `cargo-nextest` rely on: `--list --format terse`,
//! `--ignored`, name filters, and `--exact <name>`.

use std::panic::{UnwindSafe, catch_unwind};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use crate::harness::sweep_leftovers;

/// After how long nextest ends a test (`.config/nextest.toml`: `slow-timeout` of 30 s,
/// `terminate-after = 4`).
pub const RUNNER_LIMIT: Duration = Duration::from_secs(120);

/// When a scenario that is still running says so itself.
const OVERDUE_AFTER: Duration = Duration::from_secs(100);

/// A scenario: its name and its body. A failed check is an `Err` or a panic; both unwind
/// through the guards that stop the scenario's processes.
pub type Scenario = (&'static str, fn() -> anyhow::Result<()>);

/// The outcome of running one scenario.
fn run_one(body: impl FnOnce() -> anyhow::Result<()> + UnwindSafe) -> Result<(), String> {
    match catch_unwind(body) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(format!("{error:#}")),
        Err(panic) => Err(panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|text| (*text).to_owned()))
            .unwrap_or_else(|| "panicked".to_owned())),
    }
}

/// The names `args` select, in the order of `names`.
fn select<'a>(names: &[&'a str], args: &[String]) -> Vec<&'a str> {
    let has = |flag: &str| args.iter().any(|arg| arg == flag);
    // None of the scenarios is an ignored one.
    if has("--ignored") {
        return Vec::new();
    }
    // Every argument that is neither an option nor an option's value is a name filter.
    let mut filters = Vec::new();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--format" | "--test-threads" | "--color" | "--skip" | "-Z" => drop(rest.next()),
            option if option.starts_with('-') => {}
            filter => filters.push(filter),
        }
    }
    let exact = has("--exact");
    names
        .iter()
        .copied()
        .filter(|name| {
            filters.is_empty()
                || filters.iter().any(
                    |filter| {
                        if exact { name == filter } else { name.contains(filter) }
                    },
                )
        })
        .collect()
}

/// Runs the scenarios the command line selects and exits. Never returns.
///
/// First it does what every Console launcher does first (spec §6.7; WP M0-02): if this
/// process was started as the broker helper, it does that job and exits. Before the first
/// scenario it asks daemons that a killed earlier run left behind to stop
/// ([`sweep_leftovers`]).
pub fn main(scenarios: &[Scenario]) -> ! {
    if let Some(code) = console_platform::spawn::broker_helper_main() {
        std::process::exit(code);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let names: Vec<&str> = scenarios.iter().map(|(name, _)| *name).collect();
    let selected = select(&names, &args);
    if args.iter().any(|arg| arg == "--list") {
        for name in selected {
            println!("{name}: test");
        }
        std::process::exit(0);
    }

    let sweep = sweep_leftovers();
    if sweep.stale > 0 || sweep.refused > 0 {
        eprintln!(
            "leftovers of an earlier run: {} marker(s), {} daemon(s) stopped, {} still running, \
             {} file(s) refused",
            sweep.stale, sweep.stopped, sweep.still_running, sweep.refused
        );
    }

    println!("running {} tests", selected.len());
    let mut failed = Vec::new();
    for (name, body) in scenarios.iter().filter(|(name, _)| selected.contains(name)) {
        // Every bound a scenario waits on is shorter than nextest's limit, so a stuck step
        // fails with its own message. Should a chain of steps still add up to the limit, this
        // says so before nextest ends the process without a word.
        let (finished, watch) = mpsc::channel::<()>();
        let scenario = *name;
        let overdue = std::thread::spawn(move || {
            if watch.recv_timeout(OVERDUE_AFTER) == Err(RecvTimeoutError::Timeout) {
                eprintln!(
                    "OVERDUE: scenario {scenario} has been running for {OVERDUE_AFTER:?}; the \
                     test runner ends it at {RUNNER_LIMIT:?}. A step did not fail within its \
                     own bound."
                );
            }
        });
        let outcome = run_one(*body);
        drop(finished);
        let _ = overdue.join();
        match outcome {
            Ok(()) => println!("test {name} ... ok"),
            Err(error) => {
                println!("test {name} ... FAILED\n{error}");
                failed.push(*name);
            }
        }
    }
    if failed.is_empty() {
        println!("test result: ok");
        std::process::exit(0);
    }
    println!("test result: FAILED: {}", failed.join(", "));
    std::process::exit(101);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(args: &[&str]) -> Vec<String> {
        args.iter().map(ToString::to_string).collect()
    }

    const NAMES: &[&str] = &["soak", "soak_long", "idle"];

    #[test]
    fn the_libtest_command_line_subset_selects_scenarios() {
        assert_eq!(select(NAMES, &args(&[])), NAMES);
        assert_eq!(select(NAMES, &args(&["--list", "--format", "terse"])), NAMES);
        assert_eq!(select(NAMES, &args(&["--list", "--format", "terse", "--ignored"])), [""; 0]);
        assert_eq!(select(NAMES, &args(&["soak"])), ["soak", "soak_long"]);
        assert_eq!(select(NAMES, &args(&["--exact", "soak", "--nocapture"])), ["soak"]);
        assert_eq!(select(NAMES, &args(&["--test-threads", "1", "idle"])), ["idle"]);
        assert_eq!(select(NAMES, &args(&["--exact", "nothing"])), [""; 0]);
    }

    #[test]
    fn an_error_and_a_panic_are_both_failures() {
        assert_eq!(run_one(|| Ok(())), Ok(()));
        assert_eq!(run_one(|| anyhow::bail!("wrong")), Err("wrong".to_owned()));
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let outcome = run_one(|| panic!("boom {}", 1));
        std::panic::set_hook(hook);
        assert_eq!(outcome, Err("boom 1".to_owned()));
    }
}

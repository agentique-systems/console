//! The `main` of the Spike A suite: the part of the libtest command line that `cargo test` and
//! `cargo-nextest` use (`--list --format terse`, `--ignored`, name filters, `--exact`), one
//! test per row of the case table, a hard limit per row, and at most [`SESSION_SLOTS`] live
//! sessions at a time across every process of the run.
//!
//! Run it with `--test-threads 2` (the number of slots): with more test threads, processes
//! wait for a slot, and `cargo-nextest` ends a test after 120 s, the wait included.
//!
//! A row that outlives its hard limit fails, and the process exits right away: the session
//! Job Objects of the pseudoterminals are kill-on-close, so the exit ends every process the
//! row started (spec §6.6; on POSIX the runtime's process groups get the hang-up).

use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::report::{self, Header, RowResult, Verdict};

/// Live sessions at a time across all processes of the suite, so that a run with many test
/// threads does not start a shell per core on a machine that a person is using.
pub const SESSION_SLOTS: u32 = 2;

/// What a row may take beyond its own limit, counted from the moment it has its session slot:
/// the start of the shell before the limit's clock runs, and the end and the process proof.
pub const HARD_GRACE: Duration = Duration::from_secs(40);

/// What a row that never takes a session slot may take.
const UNSTARTED_LIMIT: Duration = Duration::from_secs(600);

/// Tells the runner that the row has its session slot: its hard limit counts from now.
pub struct Started(mpsc::Sender<Message>);

impl Started {
    /// The row has its session slot.
    pub fn now(&self) {
        let _ = self.0.send(Message::Started);
    }
}

enum Message {
    Started,
    Done(Box<RowResult>),
}

/// One row of the case table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowSpec {
    /// The pseudoterminal build.
    pub build: String,
    /// The shell.
    pub shell: String,
    /// The case.
    pub case: String,
    /// The row's own time limit, from the start of its session to its end.
    pub limit: Duration,
}

impl RowSpec {
    /// `build::shell::case`.
    pub fn name(&self) -> String {
        report::row_name(&self.build, &self.shell, &self.case)
    }
}

/// The names `args` select, in the order of `names`.
pub fn select(names: &[String], args: &[String]) -> Vec<String> {
    let has = |flag: &str| args.iter().any(|arg| arg == flag);
    // No row is an ignored one.
    if has("--ignored") {
        return Vec::new();
    }
    let mut filters = Vec::new();
    let mut skips = Vec::new();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--skip" => skips.extend(rest.next()),
            "--format" | "--test-threads" | "--color" | "-Z" | "--logfile" => drop(rest.next()),
            option if option.starts_with('-') => {}
            filter => filters.push(filter),
        }
    }
    let exact = has("--exact");
    let matches =
        |name: &str, filter: &str| if exact { name == filter } else { name.contains(filter) };
    names
        .iter()
        .filter(|name| filters.is_empty() || filters.iter().any(|filter| matches(name, filter)))
        .filter(|name| !skips.iter().any(|skip| name.contains(skip.as_str())))
        .cloned()
        .collect()
}

/// Holds one session slot while it lives.
pub struct Slot(#[allow(dead_code)] fs::File);

/// Waits for a session slot (blocking in the operating system's file lock, no polling).
pub fn session_slot() -> std::io::Result<Slot> {
    let dir = slots_dir();
    fs::create_dir_all(&dir)?;
    let mut files = (0..SESSION_SLOTS)
        .map(|index| {
            fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(dir.join(format!("slot-{index}.lock")))
        })
        .collect::<std::io::Result<Vec<_>>>()?;
    // Start at a different slot in every process, so that waiters spread out. A lock file
    // cannot be waited on together with another one, so a process that finds every slot
    // taken looks again every 50 ms, which costs nothing next to a shell.
    let first = std::process::id() % SESSION_SLOTS;
    loop {
        for offset in 0..SESSION_SLOTS {
            let index = ((first + offset) % SESSION_SLOTS) as usize;
            match files[index].try_lock() {
                Ok(()) => return Ok(Slot(files.swap_remove(index))),
                Err(fs::TryLockError::WouldBlock) => {}
                Err(fs::TryLockError::Error(error)) => return Err(error),
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn slots_dir() -> PathBuf {
    std::env::temp_dir().join("console-spike-a").join("slots")
}

fn panic_text(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|text| (*text).to_owned()))
        .unwrap_or_else(|| "panicked".to_owned())
}

fn failed(spec: &RowSpec, reason: String, started: Instant) -> RowResult {
    RowResult {
        build: spec.build.clone(),
        shell: spec.shell.clone(),
        case: spec.case.clone(),
        verdict: Verdict::Fail,
        reason,
        detail: String::new(),
        facts: Vec::new(),
        millis: started.elapsed().as_millis(),
    }
}

fn record(result: &RowResult, header: &Header) {
    match report::record(&report::run_dir(), result, header) {
        Ok(path) => println!("result document: {}", path.display()),
        Err(error) => {
            println!("WARNING: the result of {} was not recorded: {error}", result.name())
        }
    }
}

/// Runs the rows the command line selects, one after the other, and exits. Never returns.
pub fn main(rows: &[RowSpec], header: &Header, run: fn(&RowSpec, &Started) -> RowResult) -> ! {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let names: Vec<String> = rows.iter().map(RowSpec::name).collect();
    let selected = select(&names, &args);
    if args.iter().any(|arg| arg == "--list") {
        for name in &selected {
            println!("{name}: test");
        }
        std::process::exit(0);
    }
    println!("running {} tests", selected.len());
    if !super::opted_in_here() {
        // Nothing is started and nothing is written: every selected row passes as a skip.
        for name in &selected {
            println!("SKIP: {name}: {}\ntest {name} ... ok", super::OPT_IN_SKIP);
        }
        println!("test result: ok");
        std::process::exit(0);
    }
    let mut failures = Vec::new();
    for spec in rows.iter().filter(|spec| selected.contains(&spec.name())) {
        let name = spec.name();
        let started = Instant::now();
        let (sender, receiver) = mpsc::channel();
        let owned = spec.clone();
        let worker = std::thread::Builder::new().name(name.clone()).spawn(move || {
            let clock = Started(sender.clone());
            let result =
                catch_unwind(AssertUnwindSafe(|| run(&owned, &clock))).unwrap_or_else(|panic| {
                    failed(&owned, format!("the row panicked: {}", panic_text(&*panic)), started)
                });
            let _ = sender.send(Message::Done(Box::new(result)));
        });
        let hard = spec.limit + HARD_GRACE;
        let result = match worker {
            Ok(_) => {
                let mut deadline = Instant::now() + UNSTARTED_LIMIT;
                loop {
                    let left = deadline.saturating_duration_since(Instant::now());
                    match receiver.recv_timeout(left) {
                        Ok(Message::Started) => deadline = Instant::now() + hard,
                        Ok(Message::Done(result)) => break *result,
                        Err(_) => {
                            let result = failed(
                                spec,
                                format!(
                                    "the row exceeded its hard limit ({hard:?} after it had its \
                                     session slot); the process exits, which closes the \
                                     session's kill-on-close job"
                                ),
                                started,
                            );
                            record(&result, header);
                            println!("test {name} ... FAILED\n{}", result.reason);
                            std::process::exit(101);
                        }
                    }
                }
            }
            Err(error) => failed(spec, format!("cannot start the row's thread: {error}"), started),
        };
        record(&result, header);
        match result.verdict {
            Verdict::Pass => println!("test {name} ... ok ({} ms)", result.millis),
            Verdict::Skip => println!("SKIP: {name}: {}\ntest {name} ... ok", result.reason),
            Verdict::Fail => {
                println!("test {name} ... FAILED\n{}\n{}", result.reason, result.detail);
                failures.push(name);
            }
        }
    }
    if failures.is_empty() {
        println!("test result: ok");
        std::process::exit(0);
    }
    println!("test result: FAILED: {}", failures.join(", "));
    std::process::exit(101);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn the_libtest_command_line_subset_selects_rows() {
        let names = strings(&["pinned::pwsh::a", "pinned::pwsh::ab", "inbox::cmd::a"]);
        assert_eq!(select(&names, &[]), names);
        assert_eq!(select(&names, &strings(&["--list", "--format", "terse"])), names);
        assert!(select(&names, &strings(&["--list", "--ignored"])).is_empty());
        assert_eq!(select(&names, &strings(&["pwsh"])), names[..2]);
        assert_eq!(
            select(&names, &strings(&["--exact", "pinned::pwsh::a", "--nocapture"])),
            names[..1]
        );
        assert_eq!(select(&names, &strings(&["--skip", "inbox"])), names[..2]);
        assert_eq!(select(&names, &strings(&["--test-threads", "1", "cmd"])), names[2..]);
    }
}

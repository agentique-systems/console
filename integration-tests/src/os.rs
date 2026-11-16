//! What the harness needs from the operating system about *processes* beyond
//! `console_platform::process`: the proof that a pinned process is the daemon the test
//! started, job objects, process groups, and process statistics (spec §6.8, §15.1 "Platform
//! adapter contract tests", §20 "Daemon killed by launcher job teardown").
//!
//! This is the only module of the crate with operating-system-specific code. Pinning, waiting
//! for, and ending a process that is not a child is `console_platform::process::ProcessHandle`;
//! what is here is what that module does not offer.
//!
//! # Rules this module keeps (COMMON.md "The machine is in use by a person")
//!
//! * A process is terminated only through a handle the test holds: the `Child` it spawned, a
//!   job object it created, or a pinned `ProcessHandle` whose identity was proven *through
//!   the handle* ([`prove_identity`]) before anything was done with it.
//! * Nothing here looks a process up by name, walks the process table, or sends a console
//!   control event. Statistics are read through a held handle.
//! * A signal is only ever sent to a process group the test created for its own child.

use std::time::Duration;

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod win;

#[cfg(unix)]
use unix as sys;
#[cfg(windows)]
use win as sys;

pub use sys::{
    HAS_PROCESS_GROUPS, HAS_PROCESS_HANDLES, Job, Stamp, child_stats, hang_up_and_kill_group,
    in_any_job, own_group, prove_identity, quiet,
};

/// Why an operating-system helper did nothing.
#[derive(Debug, thiserror::Error)]
pub enum OsError {
    /// The facility does not exist on this platform. A scenario that needs it prints a
    /// visible `SKIP:` line.
    #[error("not available on this platform: {0}")]
    Unsupported(&'static str),
    /// The operating system refused the call.
    #[error("{0}")]
    Failed(String),
}

/// A sample of a process's resource use, read through a handle the test holds. A value the
/// platform cannot provide that way is `None`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProcStats {
    /// Open kernel handles (Windows) or file descriptors (Linux).
    pub handles: Option<u32>,
    /// Threads.
    pub threads: Option<u32>,
    /// Resident memory, in bytes (the working set on Windows).
    pub working_set: Option<u64>,
    /// Kernel plus user CPU time consumed since the process started.
    pub cpu_time: Option<Duration>,
    /// CPU cycles consumed since the process started (Windows).
    pub cycles: Option<u64>,
}

impl std::fmt::Display for ProcStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fn show<T: std::fmt::Display>(value: Option<T>) -> String {
            value.map_or_else(|| "n/a".to_owned(), |value| value.to_string())
        }
        write!(
            f,
            "handles={} threads={} working_set_kib={} cpu_ms={} cycles={}",
            show(self.handles),
            show(self.threads),
            show(self.working_set.map(|bytes| bytes / 1024)),
            show(self.cpu_time.map(|time| format!("{:.3}", time.as_secs_f64() * 1000.0))),
            show(self.cycles),
        )
    }
}

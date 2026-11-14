//! Linux and macOS: process groups and what `/proc` offers. Compile-checked only until CI runs
//! on these platforms.

use std::convert::Infallible;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, SystemTime};

use rustix::process::{Pid, Signal, kill_process_group};

use super::{OsError, ProcStats};

/// Whether [`ProcessRef::open_verified`] can prove a process's identity on this platform.
pub const HAS_PROCESS_HANDLES: bool = false;

/// Whether [`hang_up_and_kill_group`] works on this platform.
pub const HAS_PROCESS_GROUPS: bool = true;

/// A point in time, recorded before the test causes a process to be started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Stamp(SystemTime);

impl Stamp {
    /// Now.
    #[must_use]
    pub fn now() -> Stamp {
        Stamp(SystemTime::now())
    }
}

/// A handle to a process that is not a child of the test.
///
/// There is none on these platforms: a process ID is only a number, which can be reused, and
/// nothing portable proves through it which process it names. So this type cannot be
/// constructed here, [`ProcessRef::open_verified`] always fails, and a scenario that needs to
/// hard-kill a daemon it did not spawn itself prints a visible `SKIP:` line.
#[derive(Debug)]
pub struct ProcessRef {
    never: Infallible,
}

impl ProcessRef {
    /// Always fails; see the type.
    pub fn open_verified(pid: u32, image: &Path, _not_before: Stamp) -> anyhow::Result<ProcessRef> {
        anyhow::bail!(
            "cannot prove that process {pid} is {}: this platform has no process handles, and \
             the harness never acts on a bare process ID",
            image.display()
        )
    }

    /// The process ID.
    #[must_use]
    pub fn pid(&self) -> u32 {
        match self.never {}
    }

    /// Whether the process has not exited yet.
    #[must_use]
    pub fn is_running(&self) -> bool {
        match self.never {}
    }

    /// Waits for the process to exit.
    #[must_use]
    pub fn wait_exit(&self, _timeout: Duration) -> bool {
        match self.never {}
    }

    /// Terminates the process.
    pub fn terminate(&self) -> anyhow::Result<()> {
        match self.never {}
    }

    /// Whether the process is a member of any job object.
    pub fn in_any_job(&self) -> anyhow::Result<bool> {
        match self.never {}
    }

    /// The process's current resource use.
    #[must_use]
    pub fn stats(&self) -> ProcStats {
        match self.never {}
    }
}

/// The resource use of a child process, from `/proc` where that exists (Linux). The child has
/// not been reaped, so its process ID still names it.
#[must_use]
pub fn child_stats(child: &Child) -> ProcStats {
    let mut stats = ProcStats::default();
    let proc = Path::new("/proc").join(child.id().to_string());
    if let Ok(status) = std::fs::read_to_string(proc.join("status")) {
        let field = |name: &str| {
            status
                .lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
                .and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
        };
        stats.threads = field("Threads").and_then(|threads| u32::try_from(threads).ok());
        stats.working_set = field("VmRSS").map(|kib| kib * 1024);
    }
    if let Ok(descriptors) = std::fs::read_dir(proc.join("fd")) {
        stats.handles = u32::try_from(descriptors.count()).ok();
    }
    stats
}

/// Nothing to do: a child never opens a window here.
pub fn quiet(_command: &mut Command) {}

/// Makes the child the leader of a new process group, so that
/// [`hang_up_and_kill_group`] reaches the child and its descendants and nothing else.
pub fn own_group(command: &mut Command) {
    command.process_group(0);
}

/// What the end of a terminal session does to a launcher: `SIGHUP` to its process group,
/// followed by `SIGKILL` (spec §6.7: the daemon must outlive this).
///
/// `child` must have been spawned with [`own_group`], so that the group is the test's own.
pub fn hang_up_and_kill_group(child: &Child) -> Result<(), OsError> {
    let failed = |what: &str, error: rustix::io::Errno| OsError::Failed(format!("{what}: {error}"));
    let group = Pid::from_raw(child.id().cast_signed())
        .ok_or_else(|| OsError::Failed("the child has no process ID".to_owned()))?;
    kill_process_group(group, Signal::HUP).map_err(|error| failed("SIGHUP", error))?;
    kill_process_group(group, Signal::KILL).map_err(|error| failed("SIGKILL", error))?;
    Ok(())
}

/// Job objects are a Windows facility. This type cannot be constructed here.
#[derive(Debug)]
pub struct Job {
    never: Infallible,
}

impl Job {
    /// Always [`OsError::Unsupported`].
    pub fn kill_on_close() -> Result<Job, OsError> {
        Err(OsError::Unsupported("job objects are a Windows facility"))
    }

    /// Puts a child of the test into the job.
    pub fn assign(&self, _child: &Child) -> anyhow::Result<()> {
        match self.never {}
    }

    /// Whether a child of the test is in this job.
    pub fn contains_child(&self, _child: &Child) -> anyhow::Result<bool> {
        match self.never {}
    }

    /// Whether another process is in this job.
    pub fn contains(&self, _process: &ProcessRef) -> anyhow::Result<bool> {
        match self.never {}
    }

    /// Closes the job.
    pub fn close(self) {
        match self.never {}
    }
}

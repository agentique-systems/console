//! How a child process ended, as a pseudo-terminal reports it (spec §6.3, §6.6 `Ended(status)`).
//!
//! The kernel lifecycle carries its own [`crate::kernel::KernelExit`]; this is the status the
//! pseudo-terminal layer and the session host read from the operating system.

/// How a child process ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExitStatus {
    /// The process exited by itself with this code.
    Code(i32),
    /// The process was ended by a signal (POSIX) or by job termination (Windows).
    Signaled(i32),
    /// The process ended but its status could not be collected.
    Unknown,
}

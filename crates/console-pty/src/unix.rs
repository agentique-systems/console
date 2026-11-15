//! POSIX implementation of the PTY adapter: a pseudoterminal whose master side stays here,
//! and a child that leads a session of its own with the other side as its controlling
//! terminal (spec §6.6 "Linux, macOS"; ADR-018: `rustix`).
//!
//! Differences between Linux and macOS are handled here, behind `cfg(target_os)`:
//!
//! * `posix_openpt` takes `O_CLOEXEC` on Linux only; elsewhere the flag is set afterwards,
//!   which leaves a window in which a process forked by another thread inherits the master
//!   side (see [`open_master`]). Children started here never do: every descriptor above 2 is
//!   marked close-on-exec between fork and exec ([`close_inherited_descriptors`]).
//! * The end of the output is `EIO` on Linux and a zero-length read on macOS.
//! * macOS answers `EPERM` when a signal is sent to a process group that holds only zombies.
//! * macOS drops output that has not been read yet when the last process of a session exits,
//!   unless the session has opened `/dev/tty` once; the child does that before `exec`.
//! * macOS's `waitid` also reports stopped children when only exits were asked for.

use std::ffi::OsStr;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use console_domain::ExitStatus;
use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, WaitIdStatus, WaitOptions};
use rustix::pty::OpenptFlags;
use rustix::termios::Winsize;

use crate::error::PtyError;
use crate::inherit::InheritedPipe;
use crate::pty::{PtyBackend, PtySize, SpawnSpec};

/// The byte the Ctrl-C key sends (spec §6.6 "Interrupt": Ctrl-C byte via PTY).
const CTRL_C: u8 = 0x03;

/// Signals whose disposition is set back to the default in the child. An ignored signal stays
/// ignored across `exec`, so a daemon started under `nohup` (which ignores `SIGHUP`) would
/// otherwise start sessions that `terminate` cannot end, and one that ignores `SIGINT` would
/// start sessions in which Ctrl-C does nothing.
const RESET_SIGNALS: [libc::c_int; 10] = [
    libc::SIGHUP,
    libc::SIGINT,
    libc::SIGQUIT,
    libc::SIGTERM,
    libc::SIGTSTP,
    libc::SIGTTIN,
    libc::SIGTTOU,
    libc::SIGCHLD,
    libc::SIGPIPE,
    libc::SIGALRM,
];

pub(crate) fn native_default() -> Result<PtyBackend, PtyError> {
    Ok(PtyBackend::Posix)
}

pub(crate) fn os_builtin() -> Result<PtyBackend, PtyError> {
    Ok(PtyBackend::Posix)
}

pub(crate) fn is_degraded(backend: &PtyBackend) -> bool {
    match backend {
        PtyBackend::Posix => false,
    }
}

pub(crate) fn spawn(
    backend: &PtyBackend,
    spec: &SpawnSpec,
    inherited: &[InheritedPipe],
) -> Result<(Pty, Reader, Writer), PtyError> {
    let PtyBackend::Posix = backend;
    check_spec(spec)?;
    // Collected before the fork: the child only reads this list.
    let keep: Vec<libc::c_int> = inherited.iter().map(|pipe| pipe.end.as_raw_fd()).collect();

    let master = open_master()?;
    rustix::pty::grantpt(&master).map_err(PtyError::os("grantpt"))?;
    rustix::pty::unlockpt(&master).map_err(PtyError::os("unlockpt"))?;
    let name = rustix::pty::ptsname(&master, Vec::new()).map_err(PtyError::os("ptsname"))?;
    // NOCTTY: the terminal must become the controlling terminal of the child, not of this
    // process. CLOEXEC: only the copies std installs as the child's stdio survive the exec.
    let terminal =
        rustix::fs::open(&name, OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC, Mode::empty())
            .map_err(PtyError::os("opening the terminal side of the pty"))?;
    rustix::termios::tcsetwinsize(&terminal, winsize(spec.size))
        .map_err(PtyError::os("setting the terminal size"))?;
    enable_utf8(&terminal)?;

    let duplicate =
        |source: io::Error| PtyError::Os { op: "duplicating the terminal descriptor", source };
    let stdin = terminal.try_clone().map_err(duplicate)?;
    let stdout = terminal.try_clone().map_err(duplicate)?;

    let mut command = Command::new(&spec.program);
    command
        .args(&spec.args)
        // The complete environment: nothing is inherited (spec §6.6 "Environment").
        .env_clear()
        .envs(spec.env.iter().map(|(name, value)| (name, value)))
        .stdin(Stdio::from(stdin))
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(terminal));
    if let Some(cwd) = &spec.cwd {
        command.current_dir(cwd);
    }
    // SAFETY: the closure runs between fork and exec, where only async-signal-safe functions
    // may be called. `become_session_leader` calls `signal`, `setsid`, `fcntl`, and `ioctl`
    // (on macOS also `open` and `close`) and nothing else: no allocation, no locks, no
    // panics. `keep` was allocated before the fork and is only read.
    unsafe { command.pre_exec(move || become_session_leader(&keep)) };

    let child = command.spawn().map_err(|source| spawn_error(source, spec))?;
    // `command` holds this process's copies of the terminal side. They must go: while any
    // copy is open here, the master side never sees the end of the output.
    drop(command);
    let pid = Pid::from_child(&child);
    // std's `Child` neither kills nor reaps when dropped. This adapter waits for the child
    // itself (`wait_for_child`), so that it can read the status without releasing the pid.
    drop(child);

    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            size: spec.size,
            status: None,
            pid_released: false,
            dropped: false,
        }),
        changed: Condvar::new(),
    });
    let for_thread = Arc::clone(&shared);
    let waiter = std::thread::Builder::new()
        .name("pty-wait".into())
        .spawn(move || wait_for_child(pid, &for_thread));
    if let Err(source) = waiter {
        // Nobody would notice the child's exit or reap it: end it rather than leave it
        // unwatched. SIGKILL cannot be caught, so the wait is short.
        let _ = rustix::process::kill_process_group(pid, Signal::KILL);
        while let Err(Errno::INTR) = rustix::process::waitpid(Some(pid), WaitOptions::empty()) {}
        return Err(PtyError::Os { op: "starting the thread that waits for the child", source });
    }

    let master = Arc::new(master);
    Ok((
        Pty { master: Arc::clone(&master), pid, shared },
        Reader { master: Arc::clone(&master), ended: false },
        Writer { master },
    ))
}

/// Rejects what `exec` cannot carry, before anything is created.
fn check_spec(spec: &SpawnSpec) -> Result<(), PtyError> {
    let has_nul = |text: &OsStr| text.as_bytes().contains(&0);
    if has_nul(&spec.program) || spec.args.iter().any(|arg| has_nul(arg)) {
        return Err(PtyError::InvalidArgument("a path or argument contains a NUL character"));
    }
    for (name, value) in &spec.env {
        if name.is_empty() {
            return Err(PtyError::InvalidArgument("an environment variable name is empty"));
        }
        if has_nul(name) || has_nul(value) {
            return Err(PtyError::InvalidArgument(
                "an environment variable contains a NUL character",
            ));
        }
        if name.as_bytes().contains(&b'=') {
            return Err(PtyError::InvalidArgument("an environment variable name contains '='"));
        }
    }
    Ok(())
}

/// Opens the master side of a new pseudoterminal, close-on-exec.
fn open_master() -> Result<OwnedFd, PtyError> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY;
    let master = rustix::pty::openpt(flags).map_err(PtyError::os("posix_openpt"))?;
    // macOS's `posix_openpt` takes no `O_CLOEXEC`, so the flag is set in a second step, and
    // there is no atomic alternative on that platform. **The race:** a process that another
    // thread forks between the two calls inherits the master side without the flag, and
    // keeps it across its `exec`. While such a stray copy is open, this session's terminal
    // side never sees a hang-up when the adapter closes its own copy, and the stray process
    // could read or write the session. Sessions started by this adapter are not affected
    // (`close_inherited_descriptors`); a daemon that forks other children on macOS should
    // start them with the same care (std's `Command` does not close inherited descriptors).
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    rustix::io::fcntl_setfd(&master, rustix::io::FdFlags::CLOEXEC)
        .map_err(PtyError::os("setting close-on-exec on the pty"))?;
    Ok(master)
}

/// Tells the line discipline that input is UTF-8 (spec §6.6 "Encoding: UTF-8 everywhere"), so
/// that erasing a character in canonical mode removes all of its bytes.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos", target_os = "ios"))]
fn enable_utf8(terminal: &OwnedFd) -> Result<(), PtyError> {
    use rustix::termios::{InputModes, OptionalActions};
    let mut modes =
        rustix::termios::tcgetattr(terminal).map_err(PtyError::os("reading the terminal modes"))?;
    modes.input_modes |= InputModes::IUTF8;
    rustix::termios::tcsetattr(terminal, OptionalActions::Now, &modes)
        .map_err(PtyError::os("setting the terminal modes"))
}

/// Platforms without an `IUTF8` terminal mode have nothing to set.
#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
)))]
fn enable_utf8(_terminal: &OwnedFd) -> Result<(), PtyError> {
    Ok(())
}

fn winsize(size: PtySize) -> Winsize {
    Winsize { ws_row: size.rows, ws_col: size.cols, ws_xpixel: 0, ws_ypixel: 0 }
}

/// Runs in the child between fork and exec, after std has made the terminal its standard
/// input, output, and error. Makes the child the leader of a new session (and so of a new
/// process group) whose controlling terminal is the pty (spec §6.6 containment).
///
/// The descriptors in `keep` (the pipe ends of `Pty::spawn_inheriting`) are the only ones above
/// 2 that survive the `exec`.
///
/// Only async-signal-safe functions are called here: `signal`, `setsid`, `ioctl`, `fcntl`, the
/// calls of [`close_inherited_descriptors`], and on macOS `open` and `close`.
fn become_session_leader(keep: &[libc::c_int]) -> io::Result<()> {
    close_inherited_descriptors();
    for &fd in keep {
        // SAFETY: F_SETFD only changes the descriptor flags of an open descriptor; clearing
        // them removes close-on-exec. `fd` is open: the parent holds it until after the spawn.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, 0) } == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    for signal in RESET_SIGNALS {
        // SAFETY: `signal` is async-signal-safe; `SIG_DFL` is a valid disposition for every
        // signal in the list. The result is ignored: the call cannot fail for these signals.
        unsafe { libc::signal(signal, libc::SIG_DFL) };
    }
    rustix::process::setsid()?;
    // SAFETY: descriptor 0 is open for the whole call: std has just installed the terminal
    // side of the pty as the standard input of this (forked) process.
    let stdin = unsafe { BorrowedFd::borrow_raw(0) };
    // A session leader without a controlling terminal acquires this one.
    rustix::process::ioctl_tiocsctty(stdin)?;
    // macOS discards output the master side has not read yet when the last process holding
    // the terminal exits, unless the session has once opened its controlling terminal by
    // name; with that reference, the kernel lets the output drain first (Ruby bug #20682).
    // `open` and `close` are async-signal-safe; a C string literal needs no allocation. A
    // failure changes nothing else, so it is ignored.
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    drop(rustix::fs::open(c"/dev/tty", OFlags::RDWR | OFlags::CLOEXEC, Mode::empty()));
    Ok(())
}

/// The highest descriptor number (exclusive) that [`close_inherited_descriptors`] visits
/// one by one where the kernel cannot mark a whole range.
const DESCRIPTOR_SCAN_LIMIT: libc::rlim_t = 65_536;

/// Makes sure that the program started in the session inherits nothing but its terminal:
/// every descriptor above 2 is marked close-on-exec (review finding 5 of WP M1-07; spec §13.2
/// "no secrets in shell environments" applies to open files as well). Runs between fork and
/// exec and calls only async-signal-safe functions (`syscall`, `getrlimit`, `fcntl`).
///
/// The descriptors are marked, not closed: std reports a failed `exec` to the parent through
/// a pipe that must stay open until the `exec` has happened.
///
/// * **Linux 5.11 and later:** one `close_range(3, ∞, CLOSE_RANGE_CLOEXEC)` call covers every
///   descriptor.
/// * **Older Linux, macOS, and others:** each descriptor from 3 up to the process's
///   descriptor limit is marked with `fcntl`. The scan is bounded by
///   [`DESCRIPTOR_SCAN_LIMIT`]: with a higher limit, descriptors numbered 65536 and above
///   are not covered.
fn close_inherited_descriptors() {
    #[cfg(target_os = "linux")]
    {
        const CLOSE_RANGE_CLOEXEC: libc::c_uint = 4;
        let first: libc::c_uint = 3;
        // SAFETY: a system call that takes three integers and touches no memory. It is made
        // through `syscall` because C libraries older than the kernel feature have no
        // wrapper for it; an unknown call or flag fails with ENOSYS or EINVAL.
        let marked = unsafe {
            libc::syscall(libc::SYS_close_range, first, libc::c_uint::MAX, CLOSE_RANGE_CLOEXEC)
        };
        if marked == 0 {
            return;
        }
    }
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: `limit` is a valid `rlimit` for the call to fill in.
    let known = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } == 0;
    let end = if known { limit.rlim_cur.min(DESCRIPTOR_SCAN_LIMIT) } else { 1024 };
    for descriptor in 3..end as libc::c_int {
        // SAFETY: F_SETFD only sets the close-on-exec flag of an open descriptor and fails
        // with EBADF for a number that is not open; nothing else can happen.
        unsafe { libc::fcntl(descriptor, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
}

/// Types the failures of `exec` that `Pty::spawn` could not rule out beforehand.
fn spawn_error(source: io::Error, spec: &SpawnSpec) -> PtyError {
    match source.kind() {
        // The working directory was checked just before, so this is the program (or its
        // interpreter).
        io::ErrorKind::NotFound => PtyError::ProgramNotFound((&spec.program).into()),
        // `EACCES` (the file is not executable, or a directory on its path cannot be
        // searched) and `EPERM` (a security module refused).
        io::ErrorKind::PermissionDenied => PtyError::AccessDenied((&spec.program).into()),
        io::ErrorKind::InvalidInput => {
            PtyError::InvalidArgument("a path, argument, or environment variable is not valid")
        }
        _ => PtyError::Os { op: "starting the program", source },
    }
}

/// What a [`Pty`] shares with the thread that waits for its child.
#[derive(Debug)]
struct Shared {
    state: Mutex<State>,
    /// Signalled when the child's end has been recorded, and when the `Pty` is dropped.
    changed: Condvar,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        // No code panics while holding the lock, and the state stays meaningful either way.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Debug)]
struct State {
    size: PtySize,
    /// How the child ended, once that has been seen.
    status: Option<ExitStatus>,
    /// The child's pid no longer belongs to this adapter: somebody else reaped the child, so
    /// the number may name another process by now and must not be signalled.
    pid_released: bool,
    /// The `Pty` has been dropped: the waiting thread may reap the child now.
    dropped: bool,
}

impl State {
    fn record(&mut self, observed: Observed) {
        match observed {
            Observed::Running => {}
            Observed::Ended(status) => {
                self.status.get_or_insert(status);
            }
            Observed::NotOurs => {
                self.status.get_or_insert(ExitStatus::Unknown);
                self.pid_released = true;
            }
        }
    }
}

/// What one look at the child says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Observed {
    /// It has not ended.
    Running,
    /// It has ended, and is kept as a zombie.
    Ended(ExitStatus),
    /// It is not this process's child any more: the process ignores `SIGCHLD`, or something
    /// else waited for it. The status is lost, and so is the claim on the pid.
    NotOurs,
}

/// Looks at the child without reaping it (`WNOWAIT`): a zombie keeps its pid, so the id of
/// the process group cannot be recycled while `terminate` and `kill` can still be called.
/// With `block`, waits until there is something to report.
fn observe(pid: Pid, block: bool) -> Result<Observed, Errno> {
    let mut options = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
    if !block {
        options |= WaitIdOptions::NOHANG;
    }
    loop {
        match rustix::process::waitid(WaitId::Pid(pid), options) {
            // macOS also reports a child that was merely stopped, although only exits were
            // asked for; such a status is "still running".
            Ok(Some(status)) => {
                return Ok(ended(&status).map_or(Observed::Running, Observed::Ended));
            }
            Ok(None) => return Ok(Observed::Running),
            Err(Errno::INTR) => {}
            Err(Errno::CHILD) => return Ok(Observed::NotOurs),
            Err(errno) => return Err(errno),
        }
    }
}

/// The body of the `pty-wait` thread, one per session: blocks until the child has ended,
/// records how, and reaps the child once the [`Pty`] has been dropped. This gives `wait` a
/// real timeout without polling, and makes `Drop` a matter of setting a flag.
fn wait_for_child(pid: Pid, shared: &Shared) {
    let observed = loop {
        match observe(pid, true) {
            // A blocking wait that reports no exit: macOS while the child is stopped (see
            // `observe`). Look again, but do not spin.
            Ok(Observed::Running) => std::thread::sleep(Duration::from_millis(20)),
            Ok(observed) => break observed,
            Err(errno) => {
                tracing::warn!(
                    pid = pid.as_raw_nonzero().get(),
                    error = %errno,
                    "pty: cannot wait for the child"
                );
                break Observed::NotOurs;
            }
        }
    };
    let mut state = shared.state();
    state.record(observed);
    shared.changed.notify_all();
    while !state.dropped {
        state = shared.changed.wait(state).unwrap_or_else(PoisonError::into_inner);
    }
    let reap = !state.pid_released;
    drop(state);
    if reap {
        // The child is a zombie by now, so this returns at once and frees the pid.
        while let Err(Errno::INTR) = rustix::process::waitpid(Some(pid), WaitOptions::empty()) {}
    }
}

/// See `crate::Pty`.
#[derive(Debug)]
pub(crate) struct Pty {
    master: Arc<OwnedFd>,
    /// The child: leader of its session and of its process group, so also the group's id.
    ///
    /// The child is **not reaped until this struct is dropped** (see [`observe`]), so the
    /// number names this session's process group for as long as it can be signalled.
    pid: Pid,
    shared: Arc<Shared>,
}

impl Pty {
    pub(crate) fn pid(&self) -> u32 {
        self.pid.as_raw_nonzero().get().unsigned_abs()
    }

    pub(crate) fn size(&self) -> PtySize {
        self.shared.state().size
    }

    pub(crate) fn resize(&self, size: PtySize) -> Result<(), PtyError> {
        // The lock also orders concurrent resizes, so the stored size is the one in effect.
        let mut state = self.shared.state();
        // The kernel sends SIGWINCH to the foreground process group.
        rustix::termios::tcsetwinsize(&*self.master, winsize(size))
            .map_err(PtyError::os("setting the terminal size"))?;
        state.size = size;
        Ok(())
    }

    pub(crate) fn hand_over(&self, _pid: u32, _pipe: InheritedPipe) -> Result<String, PtyError> {
        Err(PtyError::Unsupported("handing a pipe end to a running process"))
    }

    pub(crate) fn interrupt(&self) -> Result<(), PtyError> {
        loop {
            match rustix::io::write(&*self.master, &[CTRL_C]) {
                Ok(_) => return Ok(()),
                Err(Errno::INTR) => {}
                // Nobody holds the terminal side any more.
                Err(Errno::IO) => return Err(PtyError::Closed),
                Err(errno) => return Err(PtyError::os("writing Ctrl-C to the pty")(errno)),
            }
        }
    }

    pub(crate) fn terminate(&self) -> Result<(), PtyError> {
        self.signal_group(Signal::HUP, "sending SIGHUP to the process group")
    }

    pub(crate) fn kill(&self) -> Result<(), PtyError> {
        self.signal_group(Signal::KILL, "sending SIGKILL to the process group")
    }

    /// Sends `signal` to every process of the session's process group. An empty group is not
    /// an error: ending what has already ended is the idempotent case.
    fn signal_group(&self, signal: Signal, op: &'static str) -> Result<(), PtyError> {
        // Held across the call so that the pid cannot be released in between.
        let state = self.shared.state();
        if state.pid_released {
            return Ok(());
        }
        match rustix::process::kill_process_group(self.pid, signal) {
            Ok(()) | Err(Errno::SRCH) => Ok(()),
            // macOS answers EPERM for a group that holds only zombies; the group is this
            // adapter's own, so on that platform there is no other reason for the error.
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            Err(Errno::PERM) => {
                tracing::debug!(pid = self.pid(), op, "pty: EPERM, taken as an empty group");
                Ok(())
            }
            Err(errno) => Err(PtyError::os(op)(errno)),
        }
    }

    /// See `crate::Pty::process_count`: POSIX has no count of a process group's members.
    pub(crate) fn process_count(&self) -> Result<Option<u32>, PtyError> {
        let state = self.shared.state();
        if state.pid_released {
            return Ok(Some(0));
        }
        match rustix::process::test_kill_process_group(self.pid) {
            // Somebody is there (the child itself until it is reaped, also as a zombie).
            Ok(()) => Ok(None),
            Err(Errno::SRCH) => Ok(Some(0)),
            // macOS: a group that holds only zombies (see `signal_group`).
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            Err(Errno::PERM) => Ok(Some(0)),
            Err(errno) => Err(PtyError::os("looking at the process group")(errno)),
        }
    }

    pub(crate) fn try_wait(&self) -> Result<Option<ExitStatus>, PtyError> {
        let mut state = self.shared.state();
        if state.status.is_none() {
            // The waiting thread may be a moment behind the child's exit: look directly.
            let observed = observe(self.pid, false).map_err(PtyError::os("waitid"))?;
            state.record(observed);
        }
        Ok(state.status)
    }

    pub(crate) fn wait(&self, timeout: Duration) -> Result<Option<ExitStatus>, PtyError> {
        let deadline = Instant::now().checked_add(timeout);
        let mut state = self.shared.state();
        loop {
            if state.status.is_some() {
                return Ok(state.status);
            }
            let left = match deadline {
                Some(deadline) => deadline.saturating_duration_since(Instant::now()),
                None => Duration::MAX,
            };
            if left.is_zero() {
                drop(state);
                return self.try_wait();
            }
            // The lock is released while waiting, so `kill` and `terminate` never wait.
            state = self
                .shared
                .changed
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

impl Drop for Pty {
    /// Forced end without blocking: SIGKILL to the process group, then the waiting thread is
    /// told that it may reap the child (which it does as soon as the child has ended).
    fn drop(&mut self) {
        let mut state = self.shared.state();
        if !state.pid_released {
            // Whether or not the child itself has exited, the group may still have members.
            match rustix::process::kill_process_group(self.pid, Signal::KILL) {
                Ok(()) | Err(Errno::SRCH) => {}
                // Expected on macOS for a group that holds only zombies; anywhere else it
                // means that something is left running. Never silent either way.
                Err(Errno::PERM) if cfg!(any(target_os = "macos", target_os = "ios")) => {
                    tracing::debug!(
                        pid = self.pid(),
                        "pty drop: EPERM from kill, taken as an empty process group"
                    );
                }
                Err(errno) => {
                    tracing::warn!(
                        pid = self.pid(),
                        error = %errno,
                        "pty drop: cannot kill the process group; processes may be left"
                    );
                }
            }
        }
        state.dropped = true;
        drop(state);
        self.shared.changed.notify_all();
    }
}

/// Maps a `waitid` status to the domain's status (spec §6.2), or `None` if the status does
/// not say that the process has ended (it was stopped or continued).
fn ended(status: &WaitIdStatus) -> Option<ExitStatus> {
    if let Some(code) = status.exit_status() {
        Some(ExitStatus::Code(code))
    } else {
        status.terminating_signal().map(ExitStatus::Signaled)
    }
}

/// Whether an error from reading the master side means that every process has closed the
/// terminal side: the end of the output. Linux reports it as `EIO`; macOS reports a
/// zero-length read instead and never gets here.
fn is_end_of_output(errno: Errno) -> bool {
    errno == Errno::IO
}

/// See `crate::PtyReader`.
#[derive(Debug)]
pub(crate) struct Reader {
    master: Arc<OwnedFd>,
    /// The end of the output has been reached; it is reported from now on. (The terminal
    /// side can be reopened through its device name, which would make reads work again.)
    ended: bool,
}

impl Reader {
    pub(crate) fn take_startup_noise(&mut self) -> Vec<u8> {
        // A POSIX pty writes nothing of its own.
        Vec::new()
    }

    pub(crate) fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.ended || buf.is_empty() {
            return Ok(0);
        }
        loop {
            match rustix::io::read(&*self.master, &mut *buf) {
                Ok(0) => {
                    self.ended = true;
                    return Ok(0);
                }
                Ok(n) => return Ok(n),
                Err(Errno::INTR) => {}
                Err(errno) if is_end_of_output(errno) => {
                    self.ended = true;
                    return Ok(0);
                }
                Err(errno) => return Err(errno.into()),
            }
        }
    }
}

/// See `crate::PtyWriter`.
#[derive(Debug)]
pub(crate) struct Writer {
    master: Arc<OwnedFd>,
}

impl Writer {
    pub(crate) fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            match rustix::io::write(&*self.master, buf) {
                Ok(n) => return Ok(n),
                Err(Errno::INTR) => {}
                Err(errno) => return Err(errno.into()),
            }
        }
    }

    pub(crate) fn flush(&mut self) -> io::Result<()> {
        // Writes go straight to the terminal's input queue; there is nothing to flush.
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Unix-specific requirement of WP M1-07: `EIO` on the master side is the end of the
    /// output, and nothing else is.
    #[test]
    fn only_eio_is_the_end_of_the_output() {
        assert!(is_end_of_output(Errno::IO));
        for errno in [Errno::INTR, Errno::AGAIN, Errno::BADF, Errno::INVAL, Errno::NOMEM] {
            assert!(!is_end_of_output(errno), "{errno:?}");
        }
    }

    #[test]
    fn what_exec_cannot_carry_is_rejected_before_anything_starts() {
        let mut spec = SpawnSpec::new("/bin/sh");
        check_spec(&spec).expect("valid");
        spec.env = vec![("A=B".into(), "x".into())];
        assert!(matches!(check_spec(&spec), Err(PtyError::InvalidArgument(_))));
        spec.env = vec![("".into(), "x".into())];
        assert!(matches!(check_spec(&spec), Err(PtyError::InvalidArgument(_))));
        spec.env = vec![("A".into(), "x\0y".into())];
        assert!(matches!(check_spec(&spec), Err(PtyError::InvalidArgument(_))));
        spec.env.clear();
        spec.args = vec!["a\0b".into()];
        assert!(matches!(check_spec(&spec), Err(PtyError::InvalidArgument(_))));
    }

    /// What `exec` refuses with `EACCES` or `EPERM` is typed (WP M1-17 follow-up).
    #[test]
    fn access_denied_from_exec_is_typed() {
        let spec = SpawnSpec::new("/opt/tool/shell");
        let denied = io::Error::from(io::ErrorKind::PermissionDenied);
        match spawn_error(denied, &spec) {
            PtyError::AccessDenied(program) => {
                assert_eq!(program, std::path::PathBuf::from("/opt/tool/shell"));
            }
            other => panic!("{other:?}"),
        }
        let missing = io::Error::from(io::ErrorKind::NotFound);
        assert!(matches!(spawn_error(missing, &spec), PtyError::ProgramNotFound(_)));
        let other = io::Error::from(io::ErrorKind::OutOfMemory);
        assert!(matches!(spawn_error(other, &spec), PtyError::Os { .. }));
    }

    #[test]
    fn sizes_map_to_rows_and_columns() {
        let size = winsize(PtySize::new(132, 43));
        assert_eq!((size.ws_col, size.ws_row), (132, 43));
    }
}

//! The cross-platform PTY adapter: one API, one implementation per platform (spec §5.3 "PTY
//! sources by platform", §6.6 containment and termination table, §11.1 rules 3–4, F-040).

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use console_domain::ExitStatus;

use crate::error::PtyError;
use crate::inherit::InheritedPipe;
#[cfg(unix)]
use crate::unix as sys;
#[cfg(windows)]
use crate::win as sys;

/// Terminal size in character cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PtySize {
    /// Width in columns (`1..=32767`).
    pub cols: u16,
    /// Height in rows (`1..=32767`).
    pub rows: u16,
}

impl PtySize {
    /// The largest column or row count every platform accepts (a ConPTY coordinate is a
    /// signed 16-bit number). The limit is the same everywhere so that the layers above do
    /// not depend on the platform.
    pub const MAX: u16 = 32_767;

    /// A size of `cols` x `rows`.
    pub const fn new(cols: u16, rows: u16) -> PtySize {
        PtySize { cols, rows }
    }

    /// Fails with [`PtyError::InvalidSize`] unless both dimensions are in `1..=32767`.
    pub(crate) fn validate(self) -> Result<(), PtyError> {
        let valid = |n: u16| (1..=Self::MAX).contains(&n);
        if valid(self.cols) && valid(self.rows) {
            Ok(())
        } else {
            Err(PtyError::InvalidSize { cols: self.cols, rows: self.rows })
        }
    }
}

impl Default for PtySize {
    /// 80 columns by 24 rows.
    fn default() -> PtySize {
        PtySize { cols: 80, rows: 24 }
    }
}

/// What to start in a new session: the OS-level half of a Launch Spec (spec §6.6). Resolving
/// a program name, building the environment, and choosing the working directory happen above
/// this crate (`console_platform::procenv`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnSpec {
    /// Absolute path of the executable. Nothing is searched on `PATH` (spec §13.2).
    pub program: OsString,
    /// Arguments after the program name, passed to the program unchanged. On Windows they are
    /// quoted for the standard argument parser.
    ///
    /// **`cmd.exe` is the exception**, because it reads its command line by rules of its own.
    /// When the program is `cmd.exe` (any directory, any letter case), arguments before `/c`
    /// or `/k` must be plain switches (`/d`, `/q`, `/v:on`, …), and the arguments after it are
    /// the command and its arguments, **one each, taken literally**: `["/d", "/c", "x.bat",
    /// "a&b"]` runs `x.bat` with the argument `a&b` and nothing else. Operators
    /// (`& | < > ( ) ^`) and quotes are quoted for `cmd.exe`; `%` is escaped so that no
    /// variable is expanded (this adds `/e:ON`); `!` is made inert by adding `/v:OFF`; an
    /// argument with a line break is refused ([`PtyError::InvalidArgument`]). A ready-made
    /// command string with operators cannot be passed this way; put it in a script. Batch
    /// scripts cannot be the program itself ([`PtyError::BatchScript`]).
    pub args: Vec<OsString>,
    /// Working directory; `None` inherits the caller's.
    pub cwd: Option<PathBuf>,
    /// The **complete** environment of the child. Nothing is inherited from the calling
    /// process (spec §6.6 "Environment"): a variable that is not listed here does not exist
    /// in the session.
    pub env: Vec<(OsString, OsString)>,
    /// Initial terminal size.
    pub size: PtySize,
}

impl SpawnSpec {
    /// A spec that runs `program` with no arguments and an **empty** environment in an 80x24
    /// terminal, in the caller's working directory.
    pub fn new(program: impl Into<OsString>) -> SpawnSpec {
        SpawnSpec {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            size: PtySize::default(),
        }
    }
}

/// How native sessions are hosted on this platform (spec §5.3 "PTY sources by platform").
///
/// The variants differ per platform, so code outside this crate obtains a backend from
/// [`native_default`](Self::native_default) or [`os_builtin`](Self::os_builtin) and never
/// names a variant (spec §11.1 rule 4).
#[derive(Debug, Clone)]
pub enum PtyBackend {
    /// ConPTY: the pinned side-by-side build, or the in-box one as a fallback (ADR-015).
    #[cfg(windows)]
    Conpty(crate::conpty::ConptyApi),
    /// A POSIX pseudoterminal: the master side here, the child in a session of its own with
    /// the other side as its controlling terminal.
    #[cfg(unix)]
    Posix,
}

impl PtyBackend {
    /// The backend Console uses for native sessions.
    ///
    /// * **Windows:** the pinned ConPTY pair (spec §5.3 MUST 1), loaded by absolute path from
    ///   `<directory of the running executable>\conpty\<version>\<arch>\` (the install layout
    ///   of ADR-015). Debug builds also look in the developer cache that `cargo xtask conpty`
    ///   fills; release builds never do (spec §13.2 "Windows DLL loading": the install
    ///   directory or System32 only). If the pair is not found this fails with
    ///   [`PtyError::BackendUnavailable`]: the in-box ConPTY loses and reorders sequences on
    ///   Windows 10 and is never chosen silently.
    /// * **Linux, macOS:** the POSIX pseudoterminal; this cannot fail.
    pub fn native_default() -> Result<PtyBackend, PtyError> {
        sys::native_default()
    }

    /// The pseudoterminal that ships with the operating system.
    ///
    /// * **Windows:** the in-box ConPTY (`kernel32.dll` + `conhost.exe`): the documented
    ///   fallback (spec §11.2). On Windows 10 it is a degraded mode: shell-integration markers
    ///   arrive ahead of their text or not at all, APC and DCS strings are printed as text, and
    ///   its start-up output cannot be separated from the child's (ADR-015 "Known
    ///   limitations"). A surface using it must say so; see [`is_degraded`](Self::is_degraded).
    /// * **Linux, macOS:** the same as [`native_default`](Self::native_default).
    pub fn os_builtin() -> Result<PtyBackend, PtyError> {
        sys::os_builtin()
    }

    /// Whether this backend is known not to carry terminal output faithfully (spec P-01,
    /// §5.3): true for the in-box ConPTY, false for the pinned ConPTY and for POSIX.
    pub fn is_degraded(&self) -> bool {
        sys::is_degraded(self)
    }
}

/// A running session at the OS level: the pseudoterminal, the child process, and its
/// containment (spec §6.6). The daemon owns one per terminal session.
///
/// | Operation | Linux, macOS | Windows |
/// |---|---|---|
/// | containment | own session and process group (`setsid`), the PTY is the controlling terminal | pinned ConPTY + a Job Object per session (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) |
/// | [`interrupt`](Self::interrupt) | byte `0x03` to the PTY; the line discipline sends `SIGINT` | byte `0x03` to the ConPTY input; the console delivers `CTRL_C_EVENT` |
/// | [`terminate`](Self::terminate) | `SIGHUP` to the process group | `ClosePseudoConsole`: `CTRL_CLOSE_EVENT` to attached processes |
/// | [`kill`](Self::kill) | `SIGKILL` to the process group | `TerminateJobObject` |
///
/// **No operation implies another.** `terminate` never kills and `kill` never waits; neither
/// waits for the child. Escalation (spec §4.5 "Terminate session": graceful end, five seconds
/// of grace, forced end) is the caller's: `terminate()`, `wait(grace)`, `kill()`.
///
/// # Dropping
///
/// The daemon ends sessions explicitly (spec §4.5) and never relies on `Drop`. Dropping a
/// `Pty` is the safety net for error paths: it is a **forced end that does not block and
/// leaves no process behind**.
///
/// * **Windows:** `TerminateJobObject` ends the child and everything it started, at once.
///   `ClosePseudoConsole` then runs on a helper thread, and the console host exits once its
///   remaining output has been read. If the whole process dies instead, closing the job
///   handle has the same effect (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`).
/// * **Linux, macOS:** `SIGKILL` goes to the session's process group, and the session's
///   `pty-wait` thread reaps the child as soon as it has ended, so no zombie stays. The master
///   side closes when the [`PtyReader`] and [`PtyWriter`] are dropped as well. A process that
///   left the process group on its own (`setsid`, `setpgid`) is not reached; containing those
///   needs an OS facility beyond the process group of spec §6.6.
///
/// **What the reader sees after a drop.** Dropping the `Pty` ends the session, and the
/// [`PtyReader`] then returns the rest of the output followed by `Ok(0)`, **or an error;
/// never bytes from behind a gap**. The error case is Windows only: a console host cannot
/// exit while its output is unread, so if the reader does not read for two seconds after the
/// drop (or no longer exists), a reaper thread discards the output, and from then on every
/// read fails with [`io::ErrorKind::ConnectionAborted`]. A daemon that wants all of the
/// output therefore **keeps the `Pty` until the reader has returned `Ok(0)`**: `terminate()`
/// or `kill()`, read to the end, then drop.
///
/// # Threads
///
/// `Pty` is `Send + Sync`: one thread may wait for the child while another ends it.
/// [`wait`](Self::wait) blocks without polling on every platform (on POSIX each session has a
/// `pty-wait` thread that sleeps in `waitid` until the child ends).
///
/// On POSIX the calling process must not ignore `SIGCHLD` and must not reap children it does
/// not own (`wait(-1)`): the child's exit status would be lost (`ExitStatus::Unknown`).
#[derive(Debug)]
pub struct Pty {
    inner: sys::Pty,
}

impl Pty {
    /// Creates a pseudoterminal of `spec.size` and starts `spec.program` attached to it,
    /// contained as the table on [`Pty`] says, with exactly the environment in `spec.env`.
    ///
    /// Returns the session, the blocking read side, and the blocking write side.
    ///
    /// Spawn errors are typed: [`PtyError::ProgramNotAbsolute`],
    /// [`PtyError::ProgramNotFound`], [`PtyError::CwdNotFound`], [`PtyError::InvalidSize`],
    /// [`PtyError::InvalidArgument`], and on Windows [`PtyError::BatchScript`]. A failed spawn
    /// leaves nothing running.
    ///
    /// # Console control events on Windows: the caller's contract
    ///
    /// Spawning **clears the calling process's "ignore Ctrl-C" attribute**
    /// (`SetConsoleCtrlHandler(NULL, FALSE)`), process-wide and permanently. Children inherit
    /// that attribute; a daemon started in a new process group has it set; and a child that
    /// inherited it would never receive `CTRL_C_EVENT`, so [`interrupt`](Self::interrupt)
    /// would do nothing. A process that calls this must therefore either **have no console of
    /// its own** (then no console control event can reach it), or **install its own control
    /// handler** if it shares a console and wants to survive Ctrl-C. Installed handlers are
    /// neither inherited by children nor changed here.
    ///
    /// The POSIX counterpart needs nothing from the caller: the child starts with the default
    /// dispositions for `SIGHUP`, `SIGINT`, `SIGQUIT`, `SIGTERM`, `SIGTSTP`, `SIGTTIN`,
    /// `SIGTTOU`, `SIGCHLD`, `SIGPIPE`, and `SIGALRM`, whatever the caller ignores (a daemon
    /// started under `nohup` ignores `SIGHUP`, and a child that inherited that would not react
    /// to [`terminate`](Self::terminate)). The caller's own signal handling is not touched.
    pub fn spawn(
        backend: &PtyBackend,
        spec: &SpawnSpec,
    ) -> Result<(Pty, PtyReader, PtyWriter), PtyError> {
        Self::spawn_inheriting(backend, spec, Vec::new())
    }

    /// [`spawn`](Self::spawn), and the child also inherits the pipe ends in `inherited`, each
    /// under its [`InheritedPipe::child_name`], and nothing else of the caller's (spec §4.3:
    /// the kernel channel is "passed to it as an inherited handle … never a named,
    /// discoverable endpoint").
    ///
    /// * **Windows:** `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`, together with the pseudoconsole and
    ///   the session's Job Object; the handles are inheritable only while the process is
    ///   created.
    /// * **Linux, macOS:** every descriptor above 2 is marked close-on-exec in the child, then
    ///   exactly these are cleared again.
    ///
    /// The caller's copies are closed when this returns, whether or not the spawn succeeded:
    /// the child then holds the only copies of those ends (the caller keeps the other ends).
    ///
    /// **Process creation must be serialised in the caller.** On Windows the ends are
    /// inheritable for the duration of this call; a process that another thread of the caller
    /// creates at the same moment with handle inheritance and without a handle list (Rust's
    /// `std::process::Command` does exactly that) inherits them too. The session host starts
    /// processes from one thread only. On POSIX the ends keep close-on-exec in the caller, so a
    /// concurrent `exec` elsewhere does not see them (a concurrent `fork` copies them until its
    /// `exec`).
    pub fn spawn_inheriting(
        backend: &PtyBackend,
        spec: &SpawnSpec,
        inherited: Vec<InheritedPipe>,
    ) -> Result<(Pty, PtyReader, PtyWriter), PtyError> {
        spec.size.validate()?;
        let program = Path::new(&spec.program);
        if !program.is_absolute() {
            return Err(PtyError::ProgramNotAbsolute(program.to_path_buf()));
        }
        if let Some(cwd) = &spec.cwd
            && !cwd.is_dir()
        {
            return Err(PtyError::CwdNotFound(cwd.clone()));
        }
        // The link itself is looked at, not its target: a Windows app execution alias (how
        // Store apps such as PowerShell appear on disk) cannot be opened as a file, yet it
        // can be started. What the OS then refuses is typed by the platform code.
        let missing = match std::fs::symlink_metadata(program) {
            Ok(metadata) => metadata.is_dir(),
            Err(error) => error.kind() == io::ErrorKind::NotFound,
        };
        if missing {
            return Err(PtyError::ProgramNotFound(program.to_path_buf()));
        }
        let (pty, reader, writer) = sys::spawn(backend, spec, &inherited)?;
        // The child has its own copies now; ours must go, so that the pipes see their ends
        // when the child closes its copies.
        drop(inherited);
        tracing::debug!(
            pid = pty.pid(),
            cols = spec.size.cols,
            rows = spec.size.rows,
            degraded = backend.is_degraded(),
            "pty session spawned"
        );
        Ok((Pty { inner: pty }, PtyReader { inner: reader }, PtyWriter { inner: writer }))
    }

    /// Process id of the child (on POSIX also the id of its session and process group).
    pub fn pid(&self) -> u32 {
        self.inner.pid()
    }

    /// Hands a pipe end to the running process `pid` of this session as a **non-inheritable**
    /// handle, and returns the name under which that process finds it
    /// ([`InheritedPipe::claim`]). The caller's copy is closed. This is how the kernel channel
    /// is moved off the handles the shell inherited (k0 `rebind`, `docs/progress/spikes/K.md`):
    /// an inherited handle stays inheritable in the shell, and the programs it starts would
    /// inherit it.
    ///
    /// * **Windows:** `DuplicateHandle` into the process, with inheritance off. `pid` must be a
    ///   process in the session's Job Object: the child itself, or a process it started (a
    ///   launcher such as a .NET tool shim starts the real shell); membership is checked on the
    ///   opened process (`IsProcessInJob`), so a reused process id cannot name another process.
    ///   Otherwise [`PtyError::NotInSession`].
    /// * **Linux, macOS:** [`PtyError::Unsupported`]: a descriptor cannot be placed into a
    ///   running process this way; POSIX kernels close their channel descriptors for every
    ///   program they start instead.
    pub fn hand_over(&self, pid: u32, pipe: InheritedPipe) -> Result<String, PtyError> {
        self.inner.hand_over(pid, pipe)
    }

    /// The terminal size last set by [`spawn`](Self::spawn) or [`resize`](Self::resize).
    pub fn size(&self) -> PtySize {
        self.inner.size()
    }

    /// Changes the terminal size; the foreground program observes it (`SIGWINCH` on POSIX, a
    /// window-size event on Windows).
    ///
    /// On Windows this fails with [`PtyError::Closed`] after [`terminate`](Self::terminate).
    /// The pinned console host asks for the cursor position (`CSI 6 n`) after every resize and
    /// holds the resize back for about half a second unless the terminal answers
    /// (`CSI row ; col R`); that is the session layer's part (ADR-015).
    pub fn resize(&self, size: PtySize) -> Result<(), PtyError> {
        size.validate()?;
        self.inner.resize(size)
    }

    /// Interrupt (spec §6.6): Ctrl-C through the terminal. Writes the byte `0x03` to the
    /// terminal's input, exactly as the key would arrive. What happens is up to the terminal
    /// modes the foreground program has set: by default the line discipline sends `SIGINT` to
    /// the foreground process group (POSIX) or the console delivers `CTRL_C_EVENT` (Windows);
    /// a program in raw mode reads the byte as a key instead.
    ///
    /// This never ends the session by itself and does not wait for the program to react. The
    /// write itself waits while the terminal's input is full (a program that reads none, on
    /// POSIX with unread lines in the line discipline's buffer), until there is room or the
    /// terminal is gone: a caller that must stay responsive calls it from a thread of its own.
    pub fn interrupt(&self) -> Result<(), PtyError> {
        self.inner.interrupt()
    }

    /// Graceful end (spec §6.6): `SIGHUP` to the session's process group on POSIX;
    /// `ClosePseudoConsole` on Windows, which delivers `CTRL_CLOSE_EVENT` to every attached
    /// process and then lets the console host exit. Returns at once and is idempotent. It
    /// neither kills nor waits: a program may ignore or outlast it (Windows ends a process
    /// that is still in its close handler after about five seconds), and the caller follows
    /// up with [`wait`](Self::wait) and, if needed, [`kill`](Self::kill).
    ///
    /// This is also how a session whose child has already exited is closed: on Windows the
    /// output has no end until the pseudoconsole is closed, so call this once the child's exit
    /// has been seen and keep reading until the [`PtyReader`] reports the end. On POSIX it is a
    /// hang-up for whatever is left in the process group, and harmless when nothing is.
    ///
    /// **Keep reading while this is in progress.** With the in-box ConPTY before Windows
    /// build 26100 the close cannot finish until the output has been drained.
    pub fn terminate(&self) -> Result<(), PtyError> {
        self.inner.terminate()
    }

    /// Forced end (spec §6.6): `SIGKILL` to the session's process group on POSIX;
    /// `TerminateJobObject` on Windows, which ends the child and everything it started.
    /// Returns at once and is idempotent. It does not wait for the processes to be gone and
    /// does not close the terminal: follow up with [`wait`](Self::wait), and on Windows with
    /// [`terminate`](Self::terminate) to end the output stream.
    pub fn kill(&self) -> Result<(), PtyError> {
        self.inner.kill()
    }

    /// How many processes the session's containment holds right now (spec §6.6), where the
    /// platform can count them.
    ///
    /// * **Windows:** `Some(n)`, the number of processes running in the session's Job Object:
    ///   the child and everything it started that has not left the job. `Some(0)` when all of
    ///   them have ended. The console host is not counted.
    /// * **Linux, macOS:** a process group cannot be counted. `Some(0)` when the session's
    ///   process group has no member left, `None` when it has (their number is unknown; the
    ///   child itself is a member until this `Pty` is dropped, also after it has exited).
    ///   Processes that left the group (a shell's background jobs under job control) are not
    ///   seen.
    pub fn process_count(&self) -> Result<Option<u32>, PtyError> {
        self.inner.process_count()
    }

    /// Returns how the child ended if it has, without blocking (spec §6.2 `Exited(status)`).
    ///
    /// | Platform | The child… | Status |
    /// |---|---|---|
    /// | all | exited by itself with code `n` | `Code(n)` |
    /// | POSIX | was ended by signal `n` | `Signaled(n)` |
    /// | Windows | was ended by [`kill`](Self::kill) or a drop: the job's exit code, `0xE04B494C`, which no program returns by accident | `Signaled(9)` |
    /// | Windows | ended with the console's control-event code `0xC000013A` after [`terminate`](Self::terminate) | `Signaled(1)` |
    /// | Windows | ended with `0xC000013A` after [`interrupt`](Self::interrupt) | `Signaled(2)` |
    /// | Windows | ended with `0xC000013A` otherwise (its own doing, or Ctrl-C typed by the user) | `Code(-1073741510)` |
    /// | POSIX | was reaped by someone else (`SIGCHLD` ignored by the caller) | `Unknown` |
    ///
    /// Windows has no signals; the numbers are those of the POSIX signal the same operation
    /// sends (`SIGKILL`, `SIGHUP`, `SIGINT`), so the domain sees one vocabulary. Any other
    /// Windows exit code is reported as `Code`, reinterpreted as a signed 32-bit number.
    pub fn try_wait(&self) -> Result<Option<ExitStatus>, PtyError> {
        self.inner.try_wait()
    }

    /// Waits up to `timeout` for the child to end and returns its status, or `None` if it is
    /// still running. See [`try_wait`](Self::try_wait) for the status mapping.
    pub fn wait(&self, timeout: Duration) -> Result<Option<ExitStatus>, PtyError> {
        self.inner.wait(timeout)
    }
}

/// The read side of a session: everything the terminal's programs write, as bytes. Blocking;
/// meant to be drained by one daemon thread per session (spec §5.3 "PTY reader").
///
/// * **No byte is dropped or reordered** (spec §5.3 invariant): what `read` returns is
///   always a gapless prefix of the session's output. The only bytes kept out of the stream
///   are the transport's own start-up sequence, which
///   [`take_startup_noise`](Self::take_startup_noise) hands out. The stream is cut short in
///   one case only, and then with an error rather than silently: the [`Pty`] was dropped
///   while output was still unread (see "What the reader sees after a drop" on [`Pty`]).
/// * **The end of the output is `Ok(0)`, exactly that, on every platform**, and it is final:
///   once returned, every later read returns `Ok(0)` again. Linux reports the end as `EIO` on
///   the master side, macOS as a zero-length read, and ConPTY as a broken pipe; none of these
///   surface. `Ok(0)` is never returned before the end (unless the buffer is empty): a
///   zero-length write of the console host, which also arrives as a zero-length read, is not
///   taken for it.
/// * On POSIX the end comes when the last process holding the terminal has gone. **On Windows
///   it comes only after the pseudoconsole has been closed**: [`Pty::terminate`], or dropping
///   the [`Pty`]. A child that exits by itself does not end the stream (ADR-015).
/// * ConPTY is still not a transparent pipe (spec §5.3 "ConPTY caveat"). What the pinned
///   console host does to the stream, measured in WP M0-04 and M1-07: a bare LF arrives as
///   CR LF; after every resize it asks for the cursor position (`CSI 6 n`); and when the
///   pseudoconsole is closed it writes `CSI ? 1004 l` `CSI ? 9001 l` after the child's last
///   byte. Those are in the stream; the session layer must not turn them into blocks.
///
/// Keep reading while the session is alive: a program blocks on its next write once the
/// terminal's buffer is full. Dropping the reader ends nothing.
#[derive(Debug)]
pub struct PtyReader {
    inner: sys::Reader,
}

impl PtyReader {
    /// Bytes the transport itself wrote before the child wrote anything: transport noise that
    /// must never reach the block layer (spec §5.3 "ConPTY caveat" MUST 3).
    ///
    /// * **Pinned ConPTY:** the console host's start-up sequence, `CSI 1 t`, `CSI c`,
    ///   `CSI ? 1004 h`, `CSI ? 9001 h` (`pin::STARTUP_NOISE`). Exactly one leading copy is
    ///   taken out of the stream; if the stream does not start with it, nothing is taken out
    ///   and this is empty. A child that writes the same bytes keeps them.
    /// * **In-box ConPTY and POSIX:** always empty.
    ///
    /// The noise is known once the first [`read`](Read::read) has returned; this returns it
    /// once and is empty afterwards. Bytes in it are never also returned by `read`.
    pub fn take_startup_noise(&mut self) -> Vec<u8> {
        self.inner.take_startup_noise()
    }
}

impl Read for PtyReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

/// The write side of a session: keyboard input and terminal replies, as bytes. Blocking.
///
/// Dropping the writer ends nothing: the [`Pty`] keeps the terminal's input open, because
/// the pinned console host treats the end of its input as "the terminal is gone" and ends
/// every attached process. Writing fails once the terminal is gone.
#[derive(Debug)]
pub struct PtyWriter {
    inner: sys::Writer,
}

impl Write for PtyWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The daemon reads and writes on threads of their own and shares the `Pty` between the
    /// thread that waits for the child and the one that ends it.
    #[test]
    fn handles_can_cross_threads() {
        fn assert_send<T: Send>() {}
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Pty>();
        assert_send::<PtyReader>();
        assert_send::<PtyWriter>();
        assert_send_sync::<PtyBackend>();
    }

    #[test]
    fn sizes_must_be_within_what_every_platform_accepts() {
        for (cols, rows) in [(1, 1), (80, 24), (32_767, 32_767)] {
            PtySize::new(cols, rows).validate().expect("valid");
        }
        for (cols, rows) in [(0, 24), (80, 0), (32_768, 24), (80, u16::MAX), (0, 0)] {
            assert!(
                matches!(
                    PtySize::new(cols, rows).validate(),
                    Err(PtyError::InvalidSize { cols: c, rows: r }) if (c, r) == (cols, rows)
                ),
                "{cols}x{rows}"
            );
        }
        assert_eq!(PtySize::default(), PtySize::new(80, 24));
    }

    #[test]
    fn a_new_spec_inherits_nothing() {
        let spec = SpawnSpec::new("/bin/true");
        assert!(spec.env.is_empty() && spec.args.is_empty());
        assert_eq!((spec.cwd, spec.size), (None, PtySize::default()));
    }
}

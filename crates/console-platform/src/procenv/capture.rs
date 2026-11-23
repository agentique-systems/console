//! Captures the environment of a login shell (spec §6.7: macOS "captured once from a login
//! shell at daemon start"; Linux "optionally captured from a login shell").
//!
//! The shell runs `-l -c <script>`: a login shell, so the profile files run, but not an
//! interactive one — every session Console starts runs its own interactive shell, which reads
//! the interactive start-up files itself. The script prints the environment NUL-separated
//! (`/usr/bin/env -0`: GNU coreutils, BusyBox, and macOS 13 or later) between two markers that
//! are unique to this capture, so anything the profile prints is ignored. The shell gets no
//! standard input, runs in its own process group, and is killed with that group as soon as the
//! end marker has been read or the timeout expires.
//!
//! Only the POSIX-specific parts are behind `cfg(unix)`; the rest also compiles into Windows
//! test builds, where the tests drive it with Git Bash.

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::{EnvBlock, EnvError, NameCase, parse_env0};

/// The capture of one `LoginEnv`: made once, shared by every caller, and — when it fails — not
/// repeated for a while.
///
/// The lock is held while a capture runs. That is deliberate: callers that arrive meanwhile
/// wait for the one capture in progress instead of starting shells of their own. What must not
/// happen is that each of them then runs its *own* capture when the first one fails, because N
/// waiting spawns would take N timeouts, one after the other. So a failure is remembered for
/// `retry_after`: the waiting callers, and everyone else until that time has passed, get
/// [`EnvError::CaptureBackoff`] at once. The alternative — releasing the lock while waiting —
/// would need a second "in progress" state and a condition variable for the same result.
pub(crate) struct CaptureCache {
    state: Mutex<CaptureState>,
}

enum CaptureState {
    /// Nothing captured yet.
    Empty,
    /// The capture; never replaced.
    Captured(EnvBlock),
    /// The last capture failed at `at` with `reason` (error text; it holds no values).
    Failed { at: Instant, reason: String },
}

impl CaptureCache {
    pub(crate) fn new() -> CaptureCache {
        CaptureCache { state: Mutex::new(CaptureState::Empty) }
    }

    /// The captured environment. Runs `capture` if there is none and no failure younger than
    /// `retry_after`.
    pub(crate) fn get(
        &self,
        retry_after: Duration,
        capture: impl FnOnce() -> Result<Vec<(OsString, OsString)>, EnvError>,
    ) -> Result<EnvBlock, EnvError> {
        // The state is replaced whole, never edited in place, so it is consistent even if a
        // panic poisoned the lock.
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        match &*state {
            CaptureState::Captured(block) => return Ok(block.clone()),
            CaptureState::Failed { at, reason } => {
                if let Some(retry_in) = retry_after.checked_sub(at.elapsed())
                    && !retry_in.is_zero()
                {
                    return Err(EnvError::CaptureBackoff { reason: reason.clone(), retry_in });
                }
            }
            CaptureState::Empty => {}
        }
        match capture() {
            Ok(vars) => {
                let mut block = EnvBlock::new(NameCase::NATIVE);
                for (name, value) in vars {
                    block.set(name, value);
                }
                *state = CaptureState::Captured(block.clone());
                Ok(block)
            }
            Err(error) => {
                *state = CaptureState::Failed { at: Instant::now(), reason: error.to_string() };
                Err(error)
            }
        }
    }
}

impl std::fmt::Debug for CaptureCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never blocks (a capture may be running) and never shows a value.
        match self.state.try_lock().as_deref() {
            Ok(CaptureState::Empty) => f.write_str("not captured"),
            Ok(CaptureState::Captured(block)) => write!(f, "captured ({} variables)", block.len()),
            Ok(CaptureState::Failed { reason, .. }) => write!(f, "failed ({reason})"),
            Err(_) => f.write_str("busy"),
        }
    }
}

/// Upper bound for what a shell may print before the end marker. Environments are far smaller
/// (the kernel limits them to a few MiB at most); this only bounds memory if a profile floods
/// standard output.
pub(crate) const OUTPUT_LIMIT: usize = 8 * 1024 * 1024;

/// Variables that describe the capturing shell process itself, not the login environment.
const SHELL_ARTIFACTS: &[&str] = &["_", "SHLVL", "PWD", "OLDPWD"];

/// Shells that accept `-l -c` with the capture script (POSIX syntax, which fish 3 also reads).
const SCRIPT_SHELLS: &[&str] =
    &["sh", "bash", "zsh", "dash", "ksh", "ksh93", "mksh", "ash", "yash", "fish"];

/// Shell used when the user's shell cannot run the capture script (csh, nushell, PowerShell…).
/// It still reads `/etc/profile` and `~/.profile`.
const FALLBACK_SHELL: &str = "/bin/sh";

/// The two markers of one capture. Each is printed from two arguments, so the full marker never
/// appears in the command line and cannot be echoed by a profile that enables tracing.
#[derive(Debug, Clone)]
pub(crate) struct Markers {
    prefix: String,
    unique: String,
}

impl Markers {
    /// Markers that differ for every call in every process.
    pub(crate) fn new() -> Markers {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let count = COUNTER.fetch_add(1, Ordering::Relaxed);
        Markers {
            prefix: "__CONSOLE_ENV_".to_owned(),
            unique: format!("{:x}_{nanos:x}_{count:x}", std::process::id()),
        }
    }

    /// The marker printed before the environment.
    pub(crate) fn begin(&self) -> Vec<u8> {
        format!("{}{}_BEGIN__", self.prefix, self.unique).into_bytes()
    }

    /// The marker printed after the environment.
    pub(crate) fn end(&self) -> Vec<u8> {
        format!("{}{}_END__", self.prefix, self.unique).into_bytes()
    }

    /// The script a shell runs to print its environment between the markers.
    pub(crate) fn script(&self) -> String {
        let Markers { prefix, unique } = self;
        format!(
            "printf '%s%s' '{prefix}' '{unique}_BEGIN__'; /usr/bin/env -0; \
             printf '%s%s' '{prefix}' '{unique}_END__'"
        )
    }
}

/// The shell that actually runs the script for a user whose shell is `shell`.
pub(crate) fn script_shell(shell: &Path) -> PathBuf {
    let known = shell
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| SCRIPT_SHELLS.contains(&stem));
    if known { shell.to_path_buf() } else { PathBuf::from(FALLBACK_SHELL) }
}

/// Captures the login environment of `shell` within `timeout`. The shell starts with `base`
/// as its whole environment, or with this process's when `None`.
pub(crate) fn login_environment(
    shell: &Path,
    timeout: Duration,
    base: Option<&EnvBlock>,
) -> Result<Vec<(OsString, OsString)>, EnvError> {
    let markers = Markers::new();
    let program = script_shell(shell);
    let arguments: [OsString; 3] = ["-l".into(), "-c".into(), markers.script().into()];
    let mut vars = run(&program, &arguments, &markers, timeout, base)?;
    vars.retain(|(name, _)| !SHELL_ARTIFACTS.iter().any(|artifact| name == artifact));
    Ok(vars)
}

/// Runs `program arguments…` (with `env` as its whole environment, or this process's), reads
/// its standard output up to the end marker, and parses the environment between the markers.
/// The process (on POSIX: its whole process group) is killed and reaped before this returns,
/// whatever the outcome.
pub(crate) fn run(
    program: &Path,
    arguments: &[OsString],
    markers: &Markers,
    timeout: Duration,
    env: Option<&EnvBlock>,
) -> Result<Vec<(OsString, OsString)>, EnvError> {
    let mut command = Command::new(program);
    command.args(arguments).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    if let Some(env) = env {
        command.env_clear().envs(env.iter());
    }
    own_process_group(&mut command);
    let spawn_error = |source| EnvError::ShellSpawn { shell: program.to_path_buf(), source };
    let mut child = command.spawn().map_err(spawn_error)?;
    tracing::debug!(shell = %program.display(), pid = child.id(), "capturing login environment");

    let output = read_with_timeout(&mut child, &markers.end(), timeout);
    kill_and_reap(&mut child);

    let output = match output {
        Some(result) => result?,
        None => return Err(EnvError::Timeout { shell: program.to_path_buf(), timeout }),
    };
    let vars = parse_env0(&output, &markers.begin(), &markers.end())?;
    if vars.is_empty() {
        return Err(EnvError::EmptyCapture { shell: program.to_path_buf() });
    }
    Ok(vars)
}

/// Reads the child's standard output on a helper thread until `end` appears, the stream ends,
/// or the limit is exceeded. `None`: the timeout expired first.
fn read_with_timeout(
    child: &mut Child,
    end: &[u8],
    timeout: Duration,
) -> Option<Result<Vec<u8>, EnvError>> {
    // `stdout` was requested as a pipe in `run`, so it is present.
    let mut stdout = child.stdout.take()?;
    let end = end.to_vec();
    let (sender, receiver) = mpsc::channel();
    let reader = std::thread::Builder::new().name("procenv-capture".to_owned()).spawn(move || {
        // The receiver is gone after a timeout; nothing is left to report then.
        let _ = sender.send(read_until(&mut stdout, &end, OUTPUT_LIMIT));
    });
    if let Err(source) = reader {
        return Some(Err(EnvError::ShellIo(source)));
    }
    // After a timeout the thread ends when the pipe closes, which killing the process group
    // causes. A descendant that left the group and kept the pipe open can delay that, but not
    // this function.
    receiver.recv_timeout(timeout).ok()
}

/// Reads from `source` until `end` has been seen or the stream ends.
fn read_until(source: &mut impl Read, end: &[u8], limit: usize) -> Result<Vec<u8>, EnvError> {
    let mut output = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let read = match source.read(&mut chunk) {
            Ok(0) => return Ok(output),
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(EnvError::ShellIo(error)),
        };
        // The marker may straddle two reads: search from just before the new bytes.
        let search_from = output.len().saturating_sub(end.len());
        output.extend_from_slice(&chunk[..read]);
        if super::find(&output[search_from..], end).is_some() {
            return Ok(output);
        }
        if output.len() > limit {
            return Err(EnvError::OutputTooLarge { limit });
        }
    }
}

/// Puts the shell into its own process group so that it can be killed with everything it
/// started.
#[cfg(unix)]
fn own_process_group(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

#[cfg(not(unix))]
fn own_process_group(_command: &mut Command) {}

/// Kills the shell's process group and reaps the shell. The group is signalled before the
/// shell is reaped, so its id cannot have been reused.
#[cfg(unix)]
fn kill_and_reap(child: &mut Child) {
    use rustix::process::{Pid, Signal, kill_process_group};
    // ESRCH (everything already exited) is the normal case after a successful capture.
    let _ = kill_process_group(Pid::from_child(child), Signal::KILL);
    let _ = child.wait();
}

/// Kills and reaps the shell (test builds on Windows: no process groups).
#[cfg(not(unix))]
fn kill_and_reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn one_variable() -> Result<Vec<(OsString, OsString)>, EnvError> {
        Ok(vec![("TOKEN".into(), "secret-value".into())])
    }

    fn timed_out() -> EnvError {
        EnvError::Timeout { shell: PathBuf::from("/bin/sh"), timeout: Duration::from_secs(10) }
    }

    #[test]
    fn a_successful_capture_is_made_once() {
        let cache = CaptureCache::new();
        let mut runs = 0;
        for _ in 0..3 {
            let block = cache
                .get(Duration::from_secs(60), || {
                    runs += 1;
                    one_variable()
                })
                .expect("capture");
            assert_eq!(block.get("TOKEN"), Some(std::ffi::OsStr::new("secret-value")));
            assert_eq!(block.case(), NameCase::NATIVE);
        }
        assert_eq!(runs, 1);
    }

    #[test]
    fn a_failed_capture_is_not_repeated_before_the_retry_time() {
        let cache = CaptureCache::new();
        let retry_after = Duration::from_secs(3600);
        let first = cache.get(retry_after, || Err(timed_out())).expect_err("fails");
        assert!(matches!(first, EnvError::Timeout { .. }), "the caller that ran it: {first}");

        let started = Instant::now();
        let second = cache
            .get(retry_after, || panic!("no second capture inside the retry time"))
            .expect_err("still failing");
        assert!(started.elapsed() < Duration::from_secs(5), "answered at once");
        match second {
            EnvError::CaptureBackoff { reason, retry_in } => {
                assert_eq!(reason, timed_out().to_string());
                assert!(retry_in <= retry_after && retry_in > Duration::from_secs(3500));
            }
            other => panic!("expected a backoff error, got {other}"),
        }
    }

    #[test]
    fn a_failed_capture_is_repeated_after_the_retry_time() {
        let cache = CaptureCache::new();
        cache.get(Duration::ZERO, || Err(timed_out())).expect_err("fails");
        // Zero: the very next call tries again; a longer time that has passed does too.
        cache.get(Duration::ZERO, || Err(timed_out())).expect_err("fails again");
        std::thread::sleep(Duration::from_millis(20));
        let block = cache.get(Duration::from_millis(10), one_variable).expect("third attempt");
        assert_eq!(block.len(), 1);
        // Once captured, it stays.
        let again = cache.get(Duration::ZERO, || panic!("already captured")).expect("cached");
        assert_eq!(again, block);
    }

    #[test]
    fn callers_waiting_for_a_failing_capture_do_not_each_run_their_own() {
        let cache = CaptureCache::new();
        let runs = AtomicU64::new(0);
        let outcomes: Vec<EnvError> = std::thread::scope(|scope| {
            let callers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        cache
                            .get(Duration::from_secs(3600), || {
                                runs.fetch_add(1, Ordering::SeqCst);
                                // A profile that hangs until the timeout.
                                std::thread::sleep(Duration::from_millis(200));
                                Err(timed_out())
                            })
                            .expect_err("every caller fails")
                    })
                })
                .collect();
            callers.into_iter().map(|caller| caller.join().expect("no panic")).collect()
        });
        assert_eq!(runs.load(Ordering::SeqCst), 1, "one capture for eight spawns");
        let ran = outcomes.iter().filter(|e| matches!(e, EnvError::Timeout { .. })).count();
        let backed_off =
            outcomes.iter().filter(|e| matches!(e, EnvError::CaptureBackoff { .. })).count();
        assert_eq!((ran, backed_off), (1, 7));
    }

    #[test]
    fn debug_output_of_a_capture_shows_no_values() {
        let cache = CaptureCache::new();
        assert_eq!(format!("{cache:?}"), "not captured");
        cache.get(Duration::ZERO, one_variable).expect("capture");
        let shown = format!("{cache:?}");
        assert_eq!(shown, "captured (1 variables)");
        assert!(!shown.contains("secret-value"));

        let failed = CaptureCache::new();
        failed.get(Duration::ZERO, || Err(timed_out())).expect_err("fails");
        assert!(format!("{failed:?}").starts_with("failed (login shell"));
    }

    #[test]
    fn markers_are_unique_and_absent_from_the_script() {
        let (a, b) = (Markers::new(), Markers::new());
        assert_ne!(a.begin(), b.begin());
        assert_ne!(a.begin(), a.end());
        let script = a.script();
        for marker in [a.begin(), a.end()] {
            assert!(super::super::find(script.as_bytes(), &marker).is_none());
        }
        assert!(script.contains("/usr/bin/env -0"));
    }

    #[test]
    fn unknown_shells_fall_back_to_sh() {
        for known in ["/bin/zsh", "/usr/local/bin/fish", "/bin/bash", "/bin/sh", "bash.exe"] {
            assert_eq!(script_shell(Path::new(known)), Path::new(known));
        }
        for unknown in ["/bin/tcsh", "/usr/bin/nu", "/usr/bin/pwsh", "/opt/-bash-", ""] {
            assert_eq!(script_shell(Path::new(unknown)), Path::new(FALLBACK_SHELL));
        }
    }

    #[test]
    fn read_until_stops_at_the_marker_even_when_it_straddles_reads() {
        /// Hands out one byte per read, and fails the test if read past the marker.
        struct OneByte(Cursor<Vec<u8>>, usize);
        impl Read for OneByte {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                assert!(self.0.position() < self.1 as u64, "read past the end marker");
                self.0.read(&mut buffer[..1])
            }
        }
        let data = b"noiseA=1\0ENDtrailing".to_vec();
        let marker_end = data.len() - "trailing".len();
        let mut source = OneByte(Cursor::new(data), marker_end);
        let output = read_until(&mut source, b"END", 1024).expect("read");
        assert_eq!(output, b"noiseA=1\0END");
    }

    #[test]
    fn read_until_returns_everything_at_end_of_stream_and_enforces_the_limit() {
        let mut source = Cursor::new(b"no marker here".to_vec());
        assert_eq!(read_until(&mut source, b"END", 1024).expect("read"), b"no marker here");

        let mut flood = std::io::repeat(b'x');
        let error = read_until(&mut flood, b"END", 100_000).expect_err("limit");
        assert!(matches!(error, EnvError::OutputTooLarge { limit: 100_000 }), "{error}");
    }

    #[test]
    fn a_shell_that_cannot_be_started_is_reported() {
        let missing = Path::new("no-such-dir-for-procenv").join("sh");
        let error = run(&missing, &[], &Markers::new(), Duration::from_secs(5), None)
            .expect_err("spawn fails");
        assert!(matches!(error, EnvError::ShellSpawn { .. }), "{error}");
    }

    /// A POSIX shell to run the capture against: `/bin/sh` on POSIX systems, Git Bash's real
    /// `bash.exe` on Windows (not the `bin\bash.exe` launcher, whose child would outlive a
    /// kill). `None` after printing the reason if there is none.
    fn test_shell() -> Option<PathBuf> {
        if cfg!(unix) {
            return Some(PathBuf::from("/bin/sh"));
        }
        let candidates: Vec<PathBuf> = ["ProgramFiles", "ProgramW6432", "LOCALAPPDATA"]
            .iter()
            .filter_map(std::env::var_os)
            .flat_map(|base| {
                let base = PathBuf::from(base);
                [base.join(r"Git\usr\bin\bash.exe"), base.join(r"Programs\Git\usr\bin\bash.exe")]
            })
            .collect();
        let found = candidates.iter().find(|candidate| candidate.is_file()).cloned();
        if found.is_none() {
            eprintln!("SKIP: no POSIX shell (Git Bash) found in {candidates:?}");
        }
        found
    }

    #[test]
    fn captures_a_real_shell_environment_through_env_0() {
        let Some(shell) = test_shell() else { return };
        let markers = Markers::new();
        // Noise before and after the markers, and values that would break a line-based parser.
        let script = format!(
            "echo profile noise; export CONSOLE_CAPTURE_ML='line one\nline two' \
             CONSOLE_CAPTURE_EQ='a=b=c'; {}; echo trailing noise",
            markers.script()
        );
        let arguments: [OsString; 2] = ["-c".into(), script.into()];
        let vars =
            run(&shell, &arguments, &markers, Duration::from_secs(60), None).expect("capture");
        let get = |name: &str| {
            vars.iter().find(|(n, _)| n == name).map(|(_, v)| v.to_string_lossy().into_owned())
        };
        assert_eq!(get("CONSOLE_CAPTURE_ML").as_deref(), Some("line one\nline two"));
        assert_eq!(get("CONSOLE_CAPTURE_EQ").as_deref(), Some("a=b=c"));
        assert!(get("PATH").is_some_and(|path| !path.is_empty()), "PATH is captured");
        assert!(vars.iter().all(|(name, _)| !name.is_empty()));
    }

    /// Linux's order (spec §6.7): the login shell starts from the session and user-manager
    /// environment it is given, not from this process's.
    #[test]
    fn a_capture_starts_from_the_environment_it_is_given() {
        if !cfg!(unix) {
            eprintln!("SKIP: the base environment of a capture is a POSIX matter");
            return;
        }
        let Some(shell) = test_shell() else { return };
        let mut base = EnvBlock::new(NameCase::NATIVE);
        base.set("PATH", "/usr/bin:/bin");
        base.set("CONSOLE_CAPTURE_BASE", "from the user manager");
        let markers = Markers::new();
        let arguments: [OsString; 2] = ["-c".into(), markers.script().into()];
        let vars = run(&shell, &arguments, &markers, Duration::from_secs(60), Some(&base))
            .expect("capture");
        let get = |name: &str| {
            vars.iter().find(|(n, _)| n == name).map(|(_, v)| v.to_string_lossy().into_owned())
        };
        assert_eq!(get("CONSOLE_CAPTURE_BASE").as_deref(), Some("from the user manager"));
        assert_eq!(get("PATH").as_deref(), Some("/usr/bin:/bin"));
        assert_eq!(get("CARGO"), None, "nothing of this process's environment");
    }

    #[test]
    fn login_capture_runs_the_profile_and_drops_shell_artifacts() {
        let Some(shell) = test_shell() else { return };
        let vars = login_environment(&shell, Duration::from_secs(120), None).expect("capture");
        let has = |name: &str| vars.iter().any(|(n, _)| n == name);
        assert!(has("PATH"));
        for artifact in SHELL_ARTIFACTS {
            assert!(!has(artifact), "{artifact} describes the capturing shell");
        }
    }

    #[test]
    fn a_shell_that_never_finishes_is_killed_at_the_timeout() {
        let Some(shell) = test_shell() else { return };
        // A loop inside the shell process itself (no child to orphan), which gives up on its
        // own after 60 s should the kill ever fail.
        let script = "printf started; while [ \"$SECONDS\" != 60 ]; do :; done";
        let arguments: [OsString; 2] = ["-c".into(), script.into()];
        let timeout = Duration::from_millis(500);
        let started = Instant::now();
        let error = run(&shell, &arguments, &Markers::new(), timeout, None).expect_err("timeout");
        let elapsed = started.elapsed();
        assert!(
            matches!(&error, EnvError::Timeout { timeout: reported, .. } if *reported == timeout),
            "{error}"
        );
        assert!(elapsed >= timeout, "returned after {elapsed:?}");
        // `run` reaps the shell before it returns, so returning long before the loop's own
        // limit proves the kill.
        assert!(elapsed < Duration::from_secs(30), "returned after {elapsed:?}");
    }

    #[test]
    fn a_shell_without_markers_or_without_variables_is_an_error() {
        let Some(shell) = test_shell() else { return };
        let markers = Markers::new();
        let quiet: [OsString; 2] = ["-c".into(), "echo nothing useful".into()];
        let error =
            run(&shell, &quiet, &markers, Duration::from_secs(60), None).expect_err("no marker");
        assert!(matches!(error, EnvError::MissingMarker(_)), "{error}");

        let Markers { prefix, unique } = &markers;
        let empty =
            format!("printf '%s%s%s%s' '{prefix}' '{unique}_BEGIN__' '{prefix}' '{unique}_END__'");
        let empty: [OsString; 2] = ["-c".into(), empty.into()];
        let error =
            run(&shell, &empty, &markers, Duration::from_secs(60), None).expect_err("empty");
        assert!(matches!(error, EnvError::EmptyCapture { .. }), "{error}");
    }
}

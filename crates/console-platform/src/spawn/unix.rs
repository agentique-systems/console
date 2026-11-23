//! Linux and macOS: detached process creation (spec §6.8 "Start and discovery").
//!
//! The process leads its own session (`setsid`), so it has no controlling terminal and gets no
//! `SIGHUP` when the launcher's terminal closes. Standard input is `/dev/null`; standard output
//! and standard error are appended to the log file. Other descriptors are not inherited,
//! provided they are close-on-exec, which is what the standard library opens.
//!
//! On Linux with a systemd user manager the process is additionally moved into a transient
//! scope unit of its own (`systemd-run --user --scope`), outside the unit of whoever started
//! it: stopping the launcher's unit (the desktop's app scope of the GUI, a terminal's service)
//! leaves it running. A scope, unlike a transient service, changes nothing but the control
//! group: the process is still started by us with our environment and standard I/O,
//! `systemd-run` replaces itself with the program so the process ID is known at once, and
//! nothing is killed when the main process exits. A service would be started by the user
//! manager instead, with the manager's environment and the journal as its output, and its
//! process ID known only by asking the manager.
//!
//! A launcher outside the user manager's control groups (an SSH login, a system service such as
//! SSM's agent) gets its scope too: the user manager has the system manager move the process,
//! which systemd allows for the user's own processes (seen on the builders). Without a user
//! manager (no systemd, no user instance, a session logind does not know), or when
//! `systemd-run` fails before it runs the program, the process leads its own session only, and
//! the log says so (info, or warning when `systemd-run` failed); it is started once either way.
//! Logging out may still end it, as it ends a scope when logind's `KillUserProcesses` is set or
//! the user manager stops (spec §6.9; `docs/platform/linux.md`).

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command};

use super::{DetachedCommand, SpawnError, SpawnMethod, Spawned};

/// Entry point for [`super::spawn_detached`].
pub(super) fn spawn(cmd: &DetachedCommand) -> Result<Spawned, SpawnError> {
    #[cfg(target_os = "linux")]
    if let Some(spawned) = systemd::try_spawn(cmd)? {
        return Ok(spawned);
    }
    let child = command(cmd.program.as_os_str(), &cmd.args, cmd)?
        .spawn()
        .map_err(|source| SpawnError::Start { program: cmd.program.clone(), source })?;
    let pid = child.id();
    reap_in_background(child);
    tracing::debug!(pid, method = %SpawnMethod::Setsid, "started detached process");
    Ok(Spawned { pid, method: SpawnMethod::Setsid })
}

/// A command that runs `program` in a new session with the standard I/O, environment, and
/// working directory `cmd` asks for.
fn command<S: AsRef<OsStr>>(
    program: &OsStr,
    args: &[S],
    cmd: &DetachedCommand,
) -> Result<Command, SpawnError> {
    let log_error = |source| SpawnError::LogFile { path: cmd.log_file.clone(), source };
    let null = File::open("/dev/null").map_err(SpawnError::Stdio)?;
    let log = File::options()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(&cmd.log_file)
        .map_err(log_error)?;
    let log_for_stderr = log.try_clone().map_err(log_error)?;

    let mut command = Command::new(program);
    command
        .args(args)
        .envs(cmd.env.iter().map(|(name, value)| (name, value)))
        .current_dir(cmd.cwd.as_deref().unwrap_or(Path::new("/")))
        .stdin(null)
        .stdout(log)
        .stderr(log_for_stderr);
    // SAFETY: the closure runs in the forked child before `exec`. It calls only `setsid`,
    // which is async-signal-safe, and converts its error without allocating.
    unsafe {
        command.pre_exec(|| rustix::process::setsid().map(drop).map_err(io::Error::from));
    }
    Ok(command)
}

/// Collects the exit status when the process ends, so it never lingers as a zombie of a
/// long-lived launcher. If the launcher exits first, `init` adopts and reaps the process.
fn reap_in_background(mut child: Child) {
    let spawned =
        std::thread::Builder::new().name("console-detach-reaper".to_owned()).spawn(move || {
            let _ = child.wait();
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "cannot start the reaper thread for the detached process");
    }
}

#[cfg(target_os = "linux")]
mod systemd {
    //! `systemd-run --user --scope` (spec §6.8: "started as a transient systemd user unit when
    //! systemd is available"), so that teardown of the desktop environment's app scope does not
    //! kill it.

    use std::ffi::OsString;
    use std::hash::{BuildHasher, Hasher};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{Duration, Instant};

    use super::{DetachedCommand, SpawnError, SpawnMethod, Spawned, command, reap_in_background};

    /// How long `systemd-run` may take to register the scope before we fall back.
    const SCOPE_TIMEOUT: Duration = Duration::from_secs(5);

    /// What `systemd-run` runs in the scope: a shell that creates the start marker (`$0`) and
    /// replaces itself with the program and its arguments (`"$@"`), so the program keeps the
    /// process ID. `systemd-run --scope` runs it only once the scope exists; so a marker means
    /// "the program runs in its scope", and `systemd-run` ending without one means "it failed
    /// before the program ran".
    const MARKED_EXEC: &str = ": > \"$0\" && exec \"$@\"";

    /// Tries the systemd path. `Ok(None)` means "not available, or `systemd-run` failed before
    /// the program ran": the caller then uses plain `setsid`; each such case is logged at info
    /// or above. The program is never started twice: once it has run in its scope (its start
    /// marker exists), this returns `Ok(Some)`, however it ended.
    pub(super) fn try_spawn(cmd: &DetachedCommand) -> Result<Option<Spawned>, SpawnError> {
        static COUNTER: AtomicU32 = AtomicU32::new(0);

        // `systemd-run` reports a missing program only in the log. Let the plain path report it.
        if !cmd.program.is_file() {
            return Ok(None);
        }
        // The user manager listens on this socket; without it there is nothing to talk to.
        if crate::procenv::systemd::user_manager_socket().is_none() {
            tracing::info!(
                program = %cmd.program.display(),
                "no systemd user manager for this user: the process runs in its own session \
                 only (setsid), without a unit of its own"
            );
            return Ok(None);
        }

        // A random part too: a launcher whose process ID is reused never meets an old unit.
        let unit = format!(
            "console-detached-{}-{}-{:016x}.scope",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed),
            std::collections::hash_map::RandomState::new().build_hasher().finish()
        );
        // Next to the log file: a directory of this user's, which the caller already writes.
        let marker = marker_path(&cmd.log_file, &unit);
        let _ = std::fs::remove_file(&marker);
        let mut args: Vec<OsString> =
            ["--user", "--scope", "--quiet", "--collect"].into_iter().map(OsString::from).collect();
        args.push(format!("--unit={unit}").into());
        args.extend(["--".into(), "/bin/sh".into(), "-c".into(), MARKED_EXEC.into()]);
        args.push(marker.clone().into_os_string());
        args.push(cmd.program.clone().into_os_string());
        args.extend(cmd.args.iter().cloned());

        let mut child = match command("systemd-run".as_ref(), &args, cmd)?.spawn() {
            Ok(child) => child,
            Err(error) => {
                tracing::info!(%error, "systemd-run cannot be started: the process runs in its own session only (setsid)");
                return Ok(None);
            }
        };
        let pid = child.id();
        // Removed only once seen: the shell may create it between a look and a removal.
        let started = |marker: &Path| {
            let ran = marker.exists();
            if ran {
                let _ = std::fs::remove_file(marker);
            }
            ran
        };
        let deadline = Instant::now() + SCOPE_TIMEOUT;
        loop {
            // The program runs in its scope (or is about to: the shell replaces itself with
            // it), under the same process ID.
            if started(&marker) {
                reap_in_background(child);
                tracing::debug!(pid, unit, method = %SpawnMethod::SystemdRun, "started detached process");
                return Ok(Some(Spawned { pid, method: SpawnMethod::SystemdRun }));
            }
            match child.try_wait() {
                // The program ran in its scope and has already ended, with whatever status.
                Ok(Some(status)) if started(&marker) => {
                    tracing::debug!(pid, unit, %status, "the detached process ran in its scope and ended");
                    return Ok(Some(Spawned { pid, method: SpawnMethod::SystemdRun }));
                }
                // `systemd-run` failed before it ran the program.
                Ok(Some(status)) => {
                    tracing::warn!(%status, "systemd-run could not make the scope: the process runs in its own session only (setsid)");
                    return Ok(None);
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(%error, "cannot poll systemd-run: the process runs in its own session only (setsid)");
                    return gone(child, &marker, pid);
                }
            }
            if Instant::now() >= deadline {
                tracing::warn!(
                    "systemd-run did not make the scope in time: the process runs in its own session only (setsid)"
                );
                return gone(child, &marker, pid);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Ends a `systemd-run` that did not get the program started in time. If the program got
    /// started meanwhile (its marker appeared just now), it was ended too, by the same kill;
    /// either way nothing runs, and the caller starts the program once, in its own session.
    fn gone(
        mut child: std::process::Child,
        marker: &Path,
        pid: u32,
    ) -> Result<Option<Spawned>, SpawnError> {
        let _ = child.kill();
        let _ = child.wait();
        if marker.exists() {
            tracing::warn!(pid, "the detached process had just started in its scope and was ended");
        }
        let _ = std::fs::remove_file(marker);
        Ok(None)
    }

    /// The start marker of `unit`'s program, in the directory of `log_file`.
    fn marker_path(log_file: &Path, unit: &str) -> PathBuf {
        let dir = log_file.parent().filter(|dir| !dir.as_os_str().is_empty());
        dir.unwrap_or(Path::new(".")).join(format!(".{unit}.started"))
    }
}

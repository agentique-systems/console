//! File semantics: atomic publish, user-only permissions, retries (spec §10.1, §10.4).
//!
//! The store writes large content as files and references them from SQLite. Spec §10.1 requires
//! each file to be written by *atomic publish* (write to a temporary file, flush, rename) before
//! the metadata row that references it commits. This module is the per-platform half of that
//! rule:
//!
//! | | Windows | macOS | Linux |
//! |---|---|---|---|
//! | Flush | `FlushFileBuffers` | `F_FULLFSYNC`, falling back to `fsync` | `fsync` |
//! | Rename | `MoveFileExW(MOVEFILE_REPLACE_EXISTING \| MOVEFILE_WRITE_THROUGH)` | `rename` | `rename` |
//! | After the rename | `FlushFileBuffers` of the renamed file | `fsync` of the parent | `fsync` of the parent |
//! | User-only | protected DACL: owner and one allow entry, both the current user | `0600`/`0700` | `0600`/`0700` |
//!
//! On Windows, antivirus scanners, indexers, and backup agents open files that were just
//! written, so renames and deletes fail for a moment with a sharing violation. Every rename,
//! delete, and reopen in this module goes through [`retry_transient`] with a bounded backoff
//! (spec §10.1, §19 "Antivirus/indexer file locking").
//!
//! All functions are synchronous and may sleep while retrying; async callers run them on a
//! blocking thread.
//!
//! Paths longer than `MAX_PATH` work on Windows: the functions here convert to the `\\?\` form
//! before calling Win32 directly (spec §10.1, long-path safety). [`long_path_safe`] exposes the
//! same conversion for libraries that are not long-path aware.

use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
#[path = "fs/unix.rs"]
mod sys;
#[cfg(windows)]
#[path = "fs/win.rs"]
mod sys;

/// A failed file operation from this module (spec §10.1).
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FsError {
    /// The operating system refused `op` on `path`. Transient errors (see [`is_transient`])
    /// reach the caller only after the retry policy is exhausted.
    #[error("{op} failed for {}: {source}", .path.display())]
    Io {
        /// What was attempted, for example `"rename"`.
        op: &'static str,
        /// The path the operation was applied to.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
    /// The path cannot be used for this operation, for example a destination without a file
    /// name, or a directory path that names an existing regular file.
    #[error("{reason}: {}", .path.display())]
    InvalidPath {
        /// The offending path.
        path: PathBuf,
        /// Why it was rejected.
        reason: &'static str,
    },
}

impl FsError {
    fn io(op: &'static str, path: &Path, source: io::Error) -> Self {
        FsError::Io { op, path: path.to_path_buf(), source }
    }

    /// The underlying OS error, if this error wraps one.
    pub fn io_error(&self) -> Option<&io::Error> {
        match self {
            FsError::Io { source, .. } => Some(source),
            FsError::InvalidPath { .. } => None,
        }
    }

    /// The [`io::ErrorKind`] of the underlying error; `InvalidInput` for a rejected path.
    pub fn kind(&self) -> io::ErrorKind {
        match self {
            FsError::Io { source, .. } => source.kind(),
            FsError::InvalidPath { .. } => io::ErrorKind::InvalidInput,
        }
    }
}

/// Bounded exponential backoff for transient file errors (spec §10.1: store operations "MUST
/// retry these with bounded backoff").
///
/// `attempts` counts every call of the operation, including the first. The pause before retry
/// `n` (1-based) is `initial * 2^(n-1)`, capped at `max`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Total number of times the operation may run. `0` is treated as `1`.
    pub attempts: u32,
    /// Pause before the first retry.
    pub initial: Duration,
    /// Upper bound for a single pause.
    pub max: Duration,
}

impl RetryPolicy {
    /// The policy used by every function in this module: 10 attempts, pauses of
    /// 2, 4, 8, … ms capped at 250 ms, about 0.75 s in the worst case.
    ///
    /// A scanner usually releases a small file within a few milliseconds, so the first retries
    /// are quick; the cap keeps a stuck operation from blocking the store for long.
    pub const DEFAULT: RetryPolicy = RetryPolicy {
        attempts: 10,
        initial: Duration::from_millis(2),
        max: Duration::from_millis(250),
    };

    /// The pause before retry number `retry` (1-based). Never exceeds [`RetryPolicy::max`].
    pub fn delay(&self, retry: u32) -> Duration {
        let shift = retry.saturating_sub(1).min(31);
        self.initial.saturating_mul(1u32 << shift).min(self.max)
    }

    /// The longest total time this policy can spend sleeping.
    pub fn max_total_delay(&self) -> Duration {
        (1..self.attempts.max(1)).map(|retry| self.delay(retry)).sum()
    }
}

impl Default for RetryPolicy {
    fn default() -> Self {
        RetryPolicy::DEFAULT
    }
}

/// Whether `err` is worth retrying (spec §10.1).
///
/// On Windows: `ERROR_SHARING_VIOLATION` (32), `ERROR_LOCK_VIOLATION` (33), and
/// `ERROR_ACCESS_DENIED` (5). Access-denied is included because Windows reports it for a rename
/// over, or a delete of, a file that another process still has open or has marked for deletion;
/// a genuine permission problem also reports it, which is why retries are bounded. On every
/// platform an interrupted system call is transient.
pub fn is_transient(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::Interrupted || sys::is_transient_os(err)
}

/// Runs `op` until it succeeds, fails with a non-transient error, or `policy.attempts` is
/// reached; then returns the last result (spec §10.1).
///
/// Sleeps on the calling thread between attempts.
pub fn retry_transient<T>(
    policy: &RetryPolicy,
    op: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    retry_with(policy, op, std::thread::sleep)
}

/// [`retry_transient`] with an injectable sleep, so the backoff schedule can be tested without
/// waiting.
fn retry_with<T>(
    policy: &RetryPolicy,
    mut op: impl FnMut() -> io::Result<T>,
    mut sleep: impl FnMut(Duration),
) -> io::Result<T> {
    let attempts = policy.attempts.max(1);
    let mut attempt = 1;
    loop {
        match op() {
            Ok(value) => return Ok(value),
            Err(err) if attempt < attempts && is_transient(&err) => {
                let delay = policy.delay(attempt);
                tracing::trace!(attempt, ?delay, error = %err, "transient file error, retrying");
                sleep(delay);
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

/// Durably replaces `dest` with `temp` (spec §10.1 "Atomic publish").
///
/// Flushes `temp` to stable storage, renames it over `dest`, and makes the rename durable
/// before returning: on unix by flushing the parent directory; on Windows by flushing the
/// renamed file with `FlushFileBuffers`, because the documentation of `MoveFileExW` promises a
/// flush before return only for a move performed as a copy and delete (see the module table).
/// A reader sees either the complete old file or the complete new one, never a mixture. Both
/// paths must be on the same volume; callers create `temp` in the destination directory or a
/// sibling.
///
/// On Windows the rename fails while another process holds `dest` or `temp` open; that is
/// retried per [`RetryPolicy::DEFAULT`], and the last error is returned if the holder does not
/// let go. On failure before the rename `temp` is left in place for the caller to remove; if
/// only the flush after the rename fails, `dest` already holds the new content but the rename
/// may not be durable, and the error says so.
pub fn publish_atomic(temp: &Path, dest: &Path) -> Result<(), FsError> {
    let policy = RetryPolicy::DEFAULT;
    // Reopening can itself hit a scanner that grabbed the file when its writer closed it.
    retry_transient(&policy, || {
        let file = OpenOptions::new().write(true).open(temp)?;
        sys::sync_file(&file)
    })
    .map_err(|err| FsError::io("flush", temp, err))?;
    retry_transient(&policy, || sys::rename_replace(temp, dest))
        .map_err(|err| FsError::io("rename", dest, err))?;
    // Reopening `dest` on Windows can meet a scanner, as above.
    retry_transient(&policy, || sys::sync_renamed(dest))
        .map_err(|err| FsError::io("flush the rename of", dest, err))
}

/// Writes `bytes` to a new user-only temporary file next to `dest`, then publishes it with
/// [`publish_atomic`] (spec §10.1). The temporary file is removed if anything fails.
pub fn write_atomic(dest: &Path, bytes: &[u8]) -> Result<(), FsError> {
    if dest.file_name().is_none() {
        return Err(FsError::InvalidPath {
            path: dest.to_path_buf(),
            reason: "destination has no file name",
        });
    }
    let dir = match dest.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let (temp, mut file) = create_temp_in(dir)?;
    let result =
        file.write_all(bytes).map_err(|err| FsError::io("write", &temp, err)).and_then(|()| {
            drop(file);
            publish_atomic(&temp, dest)
        });
    if result.is_err() {
        // Best effort: the original error is the one worth reporting.
        if let Err(err) = remove_file_retrying(&temp) {
            tracing::warn!(error = %err, "could not remove temporary file after failed publish");
        }
    }
    result
}

/// Creates a uniquely named user-only temporary file in `dir`.
fn create_temp_in(dir: &Path) -> Result<(PathBuf, File), FsError> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut last = None;
    // A name collision needs a recycled process id and an identical clock reading; one fresh
    // name is enough in practice, three keeps the loop obviously bounded.
    for _ in 0..3 {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
        let name = format!(
            ".tmp-{:x}-{:x}-{:x}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed),
            nanos
        );
        let path = dir.join(name);
        match create_private_file(&path) {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => last = Some(err),
            Err(err) => return Err(err),
        }
    }
    Err(last.unwrap_or(FsError::InvalidPath {
        path: dir.to_path_buf(),
        reason: "could not pick a temporary file name",
    }))
}

/// Creates `path` and any missing ancestors as user-only directories (spec §10.1, §10.4):
/// mode `0700` on unix; on Windows a protected DACL owned by, and granting access only to, the
/// current user, inherited by everything created inside.
///
/// Only directories this call creates get those permissions. A directory that already exists is
/// left exactly as it is, so the caller decides the policy for locations it did not create.
pub fn create_private_dir_all(path: &Path) -> Result<(), FsError> {
    let target = long_path_safe(path)?;
    let mut missing: Vec<&Path> = Vec::new();
    let mut current = target.as_path();
    loop {
        match std::fs::metadata(current) {
            Ok(meta) if meta.is_dir() => break,
            Ok(_) => {
                return Err(FsError::InvalidPath {
                    path: current.to_path_buf(),
                    reason: "a file exists where a directory is needed",
                });
            }
            // Unix reports a file among the ancestors as "not a directory"; walking up finds
            // that file and reports it by name.
            Err(err)
                if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) =>
            {
                missing.push(current);
                current = current.parent().ok_or_else(|| FsError::io("stat", current, err))?;
            }
            Err(err) => return Err(FsError::io("stat", current, err)),
        }
    }
    for dir in missing.into_iter().rev() {
        match sys::create_private_dir(dir) {
            Ok(()) => {}
            // Another thread or process created it between the check and now.
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => {}
            Err(err) => return Err(FsError::io("create directory", dir, err)),
        }
    }
    Ok(())
}

/// Creates a new user-only file opened for reading and writing (spec §10.4): mode `0600` on
/// unix; on Windows a protected DACL owned by, and granting access only to, the current user.
///
/// Fails with [`io::ErrorKind::AlreadyExists`] if `path` exists, so the permissions are always
/// set at creation and there is no window in which the file is readable by others.
pub fn create_private_file(path: &Path) -> Result<File, FsError> {
    sys::create_private_file(path).map_err(|err| FsError::io("create", path, err))
}

/// Whether `path` is accessible only to the current user (spec §10.4).
///
/// Unix: owned by the user, with no group or other permission bits. Windows: every entry of
/// the DACL is an allow entry for the user, and the owner is the user or the default owner of
/// objects this process creates (the Administrators group in an elevated process), which is
/// what files created by other libraries inside a private directory get.
pub fn is_private(path: &Path) -> Result<bool, FsError> {
    sys::is_private(path).map_err(|err| FsError::io("read permissions of", path, err))
}

/// Deletes `path`, retrying transient errors (spec §10.1). A file that is already gone counts
/// as success, so cleanup can be repeated safely.
pub fn remove_file_retrying(path: &Path) -> Result<(), FsError> {
    match retry_transient(&RetryPolicy::DEFAULT, || std::fs::remove_file(path)) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(FsError::io("remove", path, err)),
    }
}

/// Returns `path` as an absolute path that libraries without long-path awareness can open
/// (spec §10.1: "long-path safe on Windows ... `\\?\` prefixes where APIs need them").
///
/// On Windows the result is the normalized `\\?\`-prefixed form, which lifts the `MAX_PATH`
/// limit. Elsewhere it is the absolute path. The file system is not consulted and the path
/// need not exist.
pub fn long_path_safe(path: &Path) -> Result<PathBuf, FsError> {
    sys::long_path(path).map_err(|err| FsError::io("resolve", path, err))
}

/// Whether `path` reaches into a WSL2 distribution through the `\\wsl.localhost\` share or its
/// older name `\\wsl$\` (spec §10.1: the store "always lives on the host filesystem, never
/// inside a WSL2 distro, and is never accessed over `\\wsl.localhost`").
///
/// The check is on the text of the path only, so it never wakes or waits for WSL. Pass an
/// absolute path (see [`long_path_safe`]): a relative one says nothing about where it points.
/// A drive letter mapped to the share, or a link that leads into it, is not recognized. It is
/// always `false` on unix, where such a share does not exist.
pub fn is_wsl_share(path: &Path) -> bool {
    sys::is_wsl_share(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transient() -> io::Error {
        // `Interrupted` is transient on every platform, so these tests run everywhere.
        io::Error::from(io::ErrorKind::Interrupted)
    }

    #[test]
    fn delay_doubles_and_is_capped() {
        let policy = RetryPolicy {
            attempts: 8,
            initial: Duration::from_millis(3),
            max: Duration::from_millis(20),
        };
        let delays: Vec<u64> = (1..=6).map(|n| policy.delay(n).as_millis() as u64).collect();
        assert_eq!(delays, [3, 6, 12, 20, 20, 20]);
        assert_eq!(policy.delay(u32::MAX), policy.max);
        assert_eq!(policy.max_total_delay(), Duration::from_millis(3 + 6 + 12 + 20 * 4));
    }

    #[test]
    fn default_policy_is_bounded_below_one_second() {
        assert!(RetryPolicy::DEFAULT.max_total_delay() < Duration::from_secs(1));
        assert_eq!(RetryPolicy::default(), RetryPolicy::DEFAULT);
    }

    #[test]
    fn retries_transient_errors_with_the_policy_schedule_then_succeeds() {
        let policy = RetryPolicy {
            attempts: 5,
            initial: Duration::from_millis(10),
            max: Duration::from_millis(25),
        };
        let mut calls = 0;
        let mut slept = Vec::new();
        let result = retry_with(
            &policy,
            || {
                calls += 1;
                if calls < 4 { Err(transient()) } else { Ok(calls) }
            },
            |d| slept.push(d),
        );
        assert_eq!(result.unwrap(), 4);
        assert_eq!(slept, [10, 20, 25].map(Duration::from_millis));
        assert!(slept.iter().all(|d| *d <= policy.max));
    }

    #[test]
    fn gives_up_with_the_last_error_after_the_attempt_limit() {
        let policy = RetryPolicy {
            attempts: 4,
            initial: Duration::from_millis(1),
            max: Duration::from_millis(2),
        };
        let mut calls = 0u32;
        let mut slept = Vec::new();
        let result: io::Result<()> = retry_with(
            &policy,
            || {
                calls += 1;
                Err(io::Error::new(io::ErrorKind::Interrupted, format!("attempt {calls}")))
            },
            |d| slept.push(d),
        );
        let err = result.unwrap_err();
        assert_eq!(calls, 4);
        assert_eq!(err.to_string(), "attempt 4");
        // One pause fewer than attempts: no sleep after the final failure.
        assert_eq!(slept.len(), 3);
        assert_eq!(slept.iter().sum::<Duration>(), policy.max_total_delay());
    }

    #[test]
    fn does_not_retry_permanent_errors() {
        let mut calls = 0;
        let mut slept = 0;
        let result: io::Result<()> = retry_with(
            &RetryPolicy::DEFAULT,
            || {
                calls += 1;
                Err(io::Error::from(io::ErrorKind::NotFound))
            },
            |_| slept += 1,
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!((calls, slept), (1, 0));
    }

    #[test]
    fn zero_attempts_still_runs_once() {
        let policy = RetryPolicy { attempts: 0, initial: Duration::ZERO, max: Duration::ZERO };
        let mut calls = 0;
        let result: io::Result<()> = retry_with(
            &policy,
            || {
                calls += 1;
                Err(transient())
            },
            |_| {},
        );
        assert!(result.is_err());
        assert_eq!(calls, 1);
    }
}

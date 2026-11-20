//! The session hosts' logs, `<log dir>/<kernel session>.log` (spec §6.3: a host appends its
//! standard output and error there), bounded in number, in total size, and each in size.
//!
//! The daemon leaves alone the logs a host may still write: those of live kernel sessions and
//! of hosts whose task runs, and every log written in the last [`Limits::quiet`] (a host whose
//! session the daemon gave up on may still run). Before it starts a host it bounds the others,
//! newest first: the newest [`Limits::files`] are kept while together they hold at most
//! [`Limits::total`] bytes, a kept log longer than [`Limits::file`] is cut to its last
//! [`Limits::file`] bytes (the end is where a failure is reported), and the rest are deleted.
//! A running host's log grows until its session ends; bounding that is the host's own
//! logging's task.

use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use console_domain::ids::KernelSessionId;

/// How much of the hosts' logs is kept *(tunable)*.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Logs of ended kernel sessions.
    pub files: usize,
    /// Bytes of one log.
    pub file: u64,
    /// Bytes of all of them.
    pub total: u64,
    /// How long after its last write a log is left alone.
    pub quiet: std::time::Duration,
}

impl Limits {
    /// The daemon's bounds: 32 logs of at most 4 MiB, 32 MiB in all, untouched for 10 minutes
    /// after their last write.
    pub const DEFAULT: Limits = Limits {
        files: 32,
        file: 4 << 20,
        total: 32 << 20,
        quiet: std::time::Duration::from_secs(600),
    };
}

/// What [`prune`] did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Pruned {
    /// Logs deleted.
    pub deleted: usize,
    /// Logs cut to their end.
    pub cut: usize,
}

/// Bounds the logs in `dir` of every kernel session but the `live` ones. Failures are logged
/// and skipped: a log that cannot be cut or deleted now is tried again before the next host.
pub fn prune(dir: &Path, live: &HashSet<KernelSessionId>, limits: Limits) -> Pruned {
    let mut pruned = Pruned::default();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return pruned,
        Err(error) => {
            tracing::warn!(dir = %dir.display(), %error, "the host logs cannot be listed");
            return pruned;
        }
    };
    let mut logs: Vec<(PathBuf, SystemTime, u64)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            let kernel = log_of(&path)?;
            if live.contains(&kernel) {
                return None;
            }
            let meta = entry.metadata().ok().filter(std::fs::Metadata::is_file)?;
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let age = SystemTime::now().duration_since(modified).unwrap_or_default();
            if age < limits.quiet {
                return None;
            }
            Some((path, modified, meta.len()))
        })
        .collect();
    logs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let (mut kept, mut total) = (0usize, 0u64);
    for (path, _, size) in logs {
        let kept_size = size.min(limits.file);
        if kept < limits.files && total + kept_size <= limits.total {
            kept += 1;
            total += kept_size;
            if size > limits.file {
                match cut(&path, limits.file) {
                    Ok(()) => pruned.cut += 1,
                    Err(error) => {
                        tracing::warn!(path = %path.display(), %error, "a host log was not cut");
                    }
                }
            }
        } else {
            match console_platform::fs::remove_file_retrying(&path) {
                Ok(()) => pruned.deleted += 1,
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "a host log was not deleted");
                }
            }
        }
    }
    pruned
}

/// The kernel session whose log `path` is.
fn log_of(path: &Path) -> Option<KernelSessionId> {
    if path.extension()? != "log" {
        return None;
    }
    path.file_stem()?.to_str()?.parse().ok()
}

/// Replaces the log with its last `keep` bytes.
fn cut(path: &Path, keep: u64) -> std::io::Result<()> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(keep)))?;
    let mut tail = Vec::with_capacity(usize::try_from(keep).unwrap_or(0));
    file.take(keep).read_to_end(&mut tail)?;
    console_platform::fs::write_atomic(path, &tail).map_err(std::io::Error::other)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn log(dir: &Path, age_secs: u64, bytes: usize) -> (KernelSessionId, PathBuf) {
        let kernel = KernelSessionId::new();
        let path = dir.join(format!("{kernel}.log"));
        let text: Vec<u8> = (0..bytes).map(|i| b'a' + u8::try_from(i % 26).unwrap()).collect();
        std::fs::write(&path, text).unwrap();
        let file = File::options().write(true).open(&path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(age_secs)).unwrap();
        (kernel, path)
    }

    #[test]
    fn the_newest_logs_are_kept_within_the_bounds_and_live_ones_are_not_touched() {
        let dir = tempfile::tempdir().unwrap();
        // Counted as cut: 8 + 10 bytes fit in 20.
        let limits = Limits { files: 2, file: 10, total: 20, quiet: Duration::from_secs(5) };
        let (_, written) = log(dir.path(), 1, 100);
        let (_, newest) = log(dir.path(), 10, 8);
        let (_, long) = log(dir.path(), 20, 26);
        let (_, third) = log(dir.path(), 30, 1);
        let (running, running_log) = log(dir.path(), 40, 100);
        let other = dir.path().join("notes.log");
        std::fs::write(&other, b"not a host log").unwrap();

        let live = HashSet::from([running]);
        assert_eq!(prune(dir.path(), &live, limits), Pruned { deleted: 1, cut: 1 });
        assert_eq!(std::fs::read(&newest).unwrap().len(), 8);
        // Cut to its last 10 bytes: 26 letters, the end kept.
        assert_eq!(std::fs::read(&long).unwrap(), b"qrstuvwxyz");
        assert!(!third.exists(), "the third newest is over the count");
        assert_eq!(std::fs::read(&running_log).unwrap().len(), 100);
        assert!(other.exists());
        assert_eq!(std::fs::read(&written).unwrap().len(), 100, "written to recently");

        // Within the bounds now: nothing more to do.
        assert_eq!(prune(dir.path(), &live, limits), Pruned::default());
    }

    #[test]
    fn logs_over_the_total_are_deleted_oldest_first() {
        let dir = tempfile::tempdir().unwrap();
        let limits = Limits { files: 10, file: 10, total: 12, quiet: Duration::ZERO };
        let (_, a) = log(dir.path(), 1, 5);
        let (_, b) = log(dir.path(), 2, 5);
        let (_, c) = log(dir.path(), 3, 5);
        assert_eq!(prune(dir.path(), &HashSet::new(), limits), Pruned { deleted: 1, cut: 0 });
        assert!(a.exists() && b.exists() && !c.exists());
        assert_eq!(prune(&dir.path().join("missing"), &HashSet::new(), limits), Pruned::default());
    }
}

//! Whether a window is open on a channel's data directory (spec §6.1: the GUI and the CLI are
//! two programs, ADR-117).
//!
//! Every window holds a shared lock on [`LOCK_FILE`] in its cache directory (`<data>/gui`, spec
//! §10.4) for as long as it runs ([`hold`]); the lock is the operating system's and goes with
//! the process however it ends. The CLI asks [`is_open`] to decide between showing something in
//! the running window and starting one: `console runbook open` creates a view, which a running
//! window shows by itself, or starts a window that shows it.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

/// The lock file in a window's cache directory.
pub const LOCK_FILE: &str = "window.lock";

/// The window's cache directory below a data directory: `<data>/gui` (spec §10.4).
#[must_use]
pub fn cache_dir(data: &Path) -> PathBuf {
    data.join("gui")
}

/// A window's hold on its cache directory; released when dropped or when the process ends.
#[derive(Debug)]
pub struct WindowLock {
    _file: File,
}

fn open(cache_dir: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(cache_dir.join(LOCK_FILE))
}

/// Holds the window's lock in `cache_dir` (which must exist), shared: any number of windows
/// may hold it at once.
///
/// # Errors
///
/// When the lock file cannot be opened or locked.
pub fn hold(cache_dir: &Path) -> io::Result<WindowLock> {
    let file = open(cache_dir)?;
    file.lock_shared()?;
    Ok(WindowLock { _file: file })
}

/// Whether a window holds its lock in `cache_dir` now. `false` when the directory or the file
/// does not exist or cannot be opened: no window ran there.
#[must_use]
pub fn is_open(cache_dir: &Path) -> bool {
    if !cache_dir.join(LOCK_FILE).is_file() {
        return false;
    }
    let Ok(file) = open(cache_dir) else { return false };
    match file.try_lock() {
        Ok(()) => false,
        Err(TryLockError::WouldBlock) => true,
        Err(TryLockError::Error(_)) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_is_open_while_it_holds_the_lock() {
        let temp = tempfile::tempdir().unwrap();
        let dir = cache_dir(temp.path());
        assert_eq!(dir, temp.path().join("gui"));
        assert!(!is_open(&dir), "no directory");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!is_open(&dir), "no lock file");
        let first = hold(&dir).unwrap();
        let second = hold(&dir).unwrap();
        assert!(is_open(&dir));
        drop(first);
        assert!(is_open(&dir), "one window still holds it");
        drop(second);
        assert!(!is_open(&dir));
        // Asking does not keep it: the lock is free again for a window.
        let again = hold(&dir).unwrap();
        assert!(is_open(&dir));
        drop(again);
    }
}

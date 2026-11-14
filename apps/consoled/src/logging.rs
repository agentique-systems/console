//! The daemon's log (spec §10.1: "bounded diagnostics logs").
//!
//! `tracing` events go to `<logs>/consoled.log`, and to standard error as well in
//! `--foreground` mode. The file is bounded: when it reaches [`MAX_LOG_BYTES`] it is renamed to
//! `consoled.log.1`, replacing the previous one, and a new file is started. So the log never
//! takes more than about twice that size.
//!
//! Every event is written with a single append, so the lines of two processes that log to
//! the same file (a daemon, and one that found the instance lock taken) do not interleave.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// The log file's name inside the channel's log directory.
pub const LOG_FILE_NAME: &str = "consoled.log";

/// Size at which the log file is rotated: 4 MiB *(tunable)*.
pub const MAX_LOG_BYTES: u64 = 4 * 1024 * 1024;

/// An append-only file that is replaced by a fresh one when it has grown to `max_bytes`.
#[derive(Debug)]
pub struct RotatingFile {
    path: PathBuf,
    max_bytes: u64,
    file: File,
    written: u64,
}

fn open_append(path: &Path) -> io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

impl RotatingFile {
    /// Opens `path` for appending, creating it when missing. Its directory must exist.
    pub fn open(path: PathBuf, max_bytes: u64) -> io::Result<Self> {
        let file = open_append(&path)?;
        let written = file.metadata()?.len();
        Ok(Self { path, max_bytes, file, written })
    }

    /// Where the previous log file is kept.
    fn rotated_path(&self) -> PathBuf {
        let mut name = self.path.clone().into_os_string();
        name.push(".1");
        PathBuf::from(name)
    }

    /// Moves the current file aside and starts a new one.
    fn rotate(&mut self) -> io::Result<()> {
        std::fs::rename(&self.path, self.rotated_path())?;
        self.file = open_append(&self.path)?;
        Ok(())
    }
}

impl Write for RotatingFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.written >= self.max_bytes {
            // A failed rotation must not lose the log: keep appending to the current file and
            // try again after the same amount.
            let _ = self.rotate();
            self.written = 0;
        }
        let n = self.file.write(buf)?;
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// Installs the process-wide `tracing` subscriber: the log file in `logs`, plus standard error
/// when `foreground`. Called once, before anything is logged.
pub fn init(logs: &Path, level: LevelFilter, foreground: bool) -> io::Result<()> {
    let file = RotatingFile::open(logs.join(LOG_FILE_NAME), MAX_LOG_BYTES)?;
    let to_file = tracing_subscriber::fmt::layer().with_ansi(false).with_writer(Mutex::new(file));
    let to_stderr = foreground
        .then(|| tracing_subscriber::fmt::layer().with_ansi(false).with_writer(io::stderr));
    tracing_subscriber::registry()
        .with(level)
        .with(to_file)
        .with(to_stderr)
        .try_init()
        .map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_is_appended_to_and_rotated_at_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LOG_FILE_NAME);
        std::fs::write(&path, "earlier run\n").unwrap();

        let mut log = RotatingFile::open(path.clone(), 64).unwrap();
        log.write_all(b"first\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "earlier run\nfirst\n");

        // Fill it past the limit; the write that finds it full starts a new file.
        log.write_all(&[b'x'; 80]).unwrap();
        assert!(!log.rotated_path().exists());
        log.write_all(b"after rotation\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "after rotation\n");
        let old = std::fs::read_to_string(log.rotated_path()).unwrap();
        assert!(old.starts_with("earlier run\nfirst\n") && old.len() == 18 + 80);

        // A second rotation replaces the first: the log stays bounded.
        log.write_all(&[b'y'; 80]).unwrap();
        log.write_all(b"third file\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "third file\n");
        let old = std::fs::read_to_string(log.rotated_path()).unwrap();
        assert!(old.starts_with("after rotation\n") && !old.contains("earlier run"));
    }

    #[test]
    fn a_second_writer_on_the_same_file_appends_whole_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LOG_FILE_NAME);
        let mut a = RotatingFile::open(path.clone(), MAX_LOG_BYTES).unwrap();
        let mut b = RotatingFile::open(path.clone(), MAX_LOG_BYTES).unwrap();
        a.write_all(b"from a\n").unwrap();
        b.write_all(b"from b\n").unwrap();
        a.write_all(b"from a again\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "from a\nfrom b\nfrom a again\n");
    }
}

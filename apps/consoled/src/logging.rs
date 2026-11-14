//! The daemon's log (spec §10.1: "bounded diagnostics logs"; §13.2: untrusted input).
//!
//! `tracing` events go to `<logs>/consoled.log`, and to standard error as well in
//! `--foreground` mode. Every event is written with a single append, so the lines of two
//! processes that log to the same file do not interleave.
//!
//! **Who may rotate.** The file is bounded: when it has reached [`MAX_LOG_BYTES`] it is renamed
//! to `consoled.log.1`, replacing the previous one, and a new file is started, so the log never
//! takes more than about twice that size. Only the daemon that holds the channel's instance
//! lock does this ([`LogHandle::allow_rotation`]). A process that has not got the lock, in
//! particular a second daemon that is about to exit because the channel is taken, only ever
//! *appends*: it must not disturb the serving daemon's log (spec §6.7).
//!
//! **Somebody else moved the file.** Before every write the writer checks that the file it
//! holds is still the one at the log's path. If it is not (renamed, replaced, or removed by
//! another process or by the user), it opens the path again instead of writing into a file
//! that nobody will look at.
//!
//! **Text from peers.** Anything a client sent that ends up in a log line goes through
//! [`sanitized`], which escapes control characters and bounds the length. A client must not
//! be able to write terminal escape sequences into the log or, with `--foreground`, into the
//! operator's terminal.

use std::fmt::{self, Write as _};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// The log file's name inside the channel's log directory.
pub const LOG_FILE_NAME: &str = "consoled.log";

/// Size at which the log file is rotated: 4 MiB *(tunable)*.
pub const MAX_LOG_BYTES: u64 = 4 * 1024 * 1024;

/// Most characters of one peer-supplied value that reach a log line *(tunable)*.
pub const MAX_LOGGED_CHARS: usize = 256;

// --- peer-supplied text ------------------------------------------------------------------

/// A value whose text is escaped and bounded when it is displayed. See [`sanitized`].
#[derive(Debug, Clone, Copy)]
pub struct Sanitized<T>(T);

/// Wraps a value that contains, or may contain, text chosen by a peer, for use in a log
/// field: `tracing::info!(client_version = %sanitized(&version), ...)`.
///
/// Control characters (C0, DEL, C1), the Unicode line and paragraph separators, the
/// bidirectional formatting characters, and the backslash are written as Rust-style escapes
/// (`\u{1b}`, `\n`, `\\`), so the output is unambiguous and inert in a terminal. At most
/// [`MAX_LOGGED_CHARS`] characters of the value are written; a longer one ends in
/// `...[truncated]`.
pub fn sanitized<T: fmt::Display>(value: T) -> Sanitized<T> {
    Sanitized(value)
}

/// Whether `c` could change how a terminal or a log viewer shows the text around it.
fn needs_escape(c: char) -> bool {
    c.is_control()
        || c == '\\'
        || matches!(
            c,
            '\u{2028}' | '\u{2029}' | '\u{200e}' | '\u{200f}' | '\u{feff}'
                | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        )
}

/// Escapes and counts what is written through it.
struct Escaping<'a, 'b> {
    out: &'a mut fmt::Formatter<'b>,
    left: usize,
    truncated: bool,
}

impl fmt::Write for Escaping<'_, '_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for c in text.chars() {
            if self.left == 0 {
                self.truncated = true;
                return Ok(());
            }
            self.left -= 1;
            if needs_escape(c) {
                // `\n`, `\t`, `\\` for the familiar ones, `\u{..}` for the rest.
                if c.is_ascii() {
                    write!(self.out, "{}", c.escape_default())?;
                } else {
                    write!(self.out, "{}", c.escape_unicode())?;
                }
            } else {
                self.out.write_char(c)?;
            }
        }
        Ok(())
    }
}

impl<T: fmt::Display> fmt::Display for Sanitized<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut escaping = Escaping { out: f, left: MAX_LOGGED_CHARS, truncated: false };
        write!(escaping, "{}", self.0)?;
        if escaping.truncated {
            f.write_str("...[truncated]")?;
        }
        Ok(())
    }
}

// --- the log file ------------------------------------------------------------------------

/// An append-only log file that follows its path and, once allowed, rotates at `max_bytes`.
#[derive(Debug)]
pub struct RotatingFile {
    path: PathBuf,
    max_bytes: u64,
    file: File,
    /// Set once this process holds the instance lock.
    may_rotate: Arc<AtomicBool>,
}

fn open_append(path: &Path) -> io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

impl RotatingFile {
    /// Opens `path` for appending, creating it when missing. Its directory must exist. The
    /// file is never renamed or truncated until `may_rotate` is set.
    pub fn open(path: PathBuf, max_bytes: u64, may_rotate: Arc<AtomicBool>) -> io::Result<Self> {
        let file = open_append(&path)?;
        Ok(Self { path, max_bytes, file, may_rotate })
    }

    /// Where the previous log file is kept.
    fn rotated_path(&self) -> PathBuf {
        let mut name = self.path.clone().into_os_string();
        name.push(".1");
        PathBuf::from(name)
    }

    /// Makes sure the file that is written next is the one at the log's path, and that it is
    /// below the size limit if this process may rotate it. Never fails: when the path cannot
    /// be opened or the file cannot be renamed, the file that is already open keeps being
    /// used, because losing log lines is worse than a log in the wrong place.
    fn prepare(&mut self) {
        let held = self.file.metadata().map(|meta| meta.len()).ok();
        let at_path = std::fs::metadata(&self.path).map(|meta| meta.len()).ok();
        // The same file has the same length through the handle and through the path. A
        // different length, or no file at the path, means the file was moved or replaced.
        if (held != at_path || held.is_none())
            && let Ok(file) = open_append(&self.path)
        {
            self.file = file;
        }
        if !self.may_rotate.load(Ordering::Relaxed) {
            return;
        }
        let len = self.file.metadata().map(|meta| meta.len()).unwrap_or(0);
        if len >= self.max_bytes
            && std::fs::rename(&self.path, self.rotated_path()).is_ok()
            && let Ok(file) = open_append(&self.path)
        {
            self.file = file;
        }
    }
}

impl Write for RotatingFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.prepare();
        self.file.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// What the daemon keeps of its log after [`init`].
#[derive(Debug, Clone)]
pub struct LogHandle {
    may_rotate: Arc<AtomicBool>,
}

impl LogHandle {
    /// Allows this process to rotate the log file. Called once the instance lock is held:
    /// from then on this process is the only daemon of the channel, and the file is its own.
    pub fn allow_rotation(&self) {
        self.may_rotate.store(true, Ordering::Relaxed);
    }
}

/// Installs the process-wide `tracing` subscriber: the log file in `logs`, plus standard error
/// when `foreground`. Called once, before anything is logged. Until
/// [`LogHandle::allow_rotation`] the file is only appended to.
pub fn init(logs: &Path, level: LevelFilter, foreground: bool) -> io::Result<LogHandle> {
    let may_rotate = Arc::new(AtomicBool::new(false));
    let file =
        RotatingFile::open(logs.join(LOG_FILE_NAME), MAX_LOG_BYTES, Arc::clone(&may_rotate))?;
    let to_file = tracing_subscriber::fmt::layer().with_ansi(false).with_writer(Mutex::new(file));
    let to_stderr = foreground
        .then(|| tracing_subscriber::fmt::layer().with_ansi(false).with_writer(io::stderr));
    tracing_subscriber::registry()
        .with(level)
        .with(to_file)
        .with(to_stderr)
        .try_init()
        .map_err(io::Error::other)?;
    Ok(LogHandle { may_rotate })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flag(value: bool) -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(value))
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    #[test]
    fn terminal_control_sequences_are_escaped() {
        // "Clear the screen and ring the bell."
        let hostile = "1.0\u{1b}[2J\u{7}";
        let shown = sanitized(hostile).to_string();
        assert_eq!(shown, "1.0\\u{1b}[2J\\u{7}");
        assert!(!shown.chars().any(char::is_control));
    }

    #[test]
    fn every_kind_of_control_character_is_escaped() {
        let hostile = "a\nb\rc\td\0e\u{7f}f\u{85}g\u{9b}h\u{2028}i\u{202e}j\\k";
        let shown = sanitized(hostile).to_string();
        assert_eq!(shown, "a\\nb\\rc\\td\\u{0}e\\u{7f}f\\u{85}g\\u{9b}h\\u{2028}i\\u{202e}j\\\\k");
        assert!(shown.is_ascii());
        // Every single control character, C0 and C1 alike.
        for code in (0u32..0x20).chain(0x7f..0xa0) {
            let c = char::from_u32(code).unwrap();
            let shown = sanitized(c).to_string();
            assert!(shown.starts_with('\\') && !shown.contains(c), "U+{code:04X}: {shown:?}");
        }
    }

    #[test]
    fn ordinary_text_is_left_alone() {
        let text = "console 0.1.0 (gui) – Größe 日本語 🙂";
        assert_eq!(sanitized(text).to_string(), text);
        // Also through `Display` of something that is not a string.
        assert_eq!(sanitized(42).to_string(), "42");
    }

    #[test]
    fn long_values_are_cut() {
        let long = "x".repeat(MAX_LOGGED_CHARS + 500);
        let shown = sanitized(&long).to_string();
        assert_eq!(shown, format!("{}...[truncated]", "x".repeat(MAX_LOGGED_CHARS)));
        let exact = "y".repeat(MAX_LOGGED_CHARS);
        assert_eq!(sanitized(&exact).to_string(), exact);
        // The bound counts characters of the input, so escapes cannot be cut in half.
        let escapes = "\u{1b}".repeat(MAX_LOGGED_CHARS + 1);
        let shown = sanitized(&escapes).to_string();
        assert_eq!(shown, format!("{}...[truncated]", "\\u{1b}".repeat(MAX_LOGGED_CHARS)));
    }

    #[test]
    fn the_lock_holder_rotates_at_the_limit_and_keeps_one_old_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LOG_FILE_NAME);
        std::fs::write(&path, "earlier run\n").unwrap();

        let mut log = RotatingFile::open(path.clone(), 64, flag(true)).unwrap();
        log.write_all(b"first\n").unwrap();
        assert_eq!(read(&path), "earlier run\nfirst\n");

        // Fill it past the limit; the write that finds it full starts a new file.
        log.write_all(&[b'x'; 80]).unwrap();
        assert!(!log.rotated_path().exists());
        log.write_all(b"after rotation\n").unwrap();
        assert_eq!(read(&path), "after rotation\n");
        let old = read(&log.rotated_path());
        assert!(old.starts_with("earlier run\nfirst\n") && old.len() == 18 + 80);

        // A second rotation replaces the first: the log stays bounded.
        log.write_all(&[b'y'; 80]).unwrap();
        log.write_all(b"third file\n").unwrap();
        assert_eq!(read(&path), "third file\n");
        let old = read(&log.rotated_path());
        assert!(old.starts_with("after rotation\n") && !old.contains("earlier run"));
    }

    /// Spec §6.7: a daemon that does not hold the instance lock must not disturb the log of
    /// the one that does. It appends, whatever the size of the file.
    #[test]
    fn a_process_without_the_lock_only_appends() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LOG_FILE_NAME);
        let full = "f".repeat(200);
        std::fs::write(&path, &full).unwrap();

        let may_rotate = flag(false);
        let mut log = RotatingFile::open(path.clone(), 64, Arc::clone(&may_rotate)).unwrap();
        log.write_all(b"another daemon already serves\n").unwrap();
        log.write_all(b"and one more line\n").unwrap();
        assert!(!log.rotated_path().exists(), "the file was renamed without the lock");
        assert_eq!(
            read(&path),
            format!("{full}another daemon already serves\nand one more line\n")
        );

        // With the lock, the same writer rotates on its next write.
        may_rotate.store(true, Ordering::Relaxed);
        log.write_all(b"now it is mine\n").unwrap();
        assert_eq!(read(&path), "now it is mine\n");
        assert!(read(&log.rotated_path()).starts_with(&full));
    }

    #[test]
    fn a_file_that_somebody_else_moved_is_not_written_into() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LOG_FILE_NAME);
        let moved = dir.path().join("moved-away.log");
        let mut log = RotatingFile::open(path.clone(), MAX_LOG_BYTES, flag(true)).unwrap();
        log.write_all(b"before\n").unwrap();

        // Renamed, nothing in its place.
        std::fs::rename(&path, &moved).unwrap();
        log.write_all(b"after the rename\n").unwrap();
        assert_eq!(read(&moved), "before\n");
        assert_eq!(read(&path), "after the rename\n");

        // Renamed and replaced by a new file, as another process's rotation would do.
        std::fs::rename(&path, &moved).unwrap();
        std::fs::write(&path, "started by somebody else\n").unwrap();
        log.write_all(b"after the replacement\n").unwrap();
        assert_eq!(read(&moved), "after the rename\n");
        assert_eq!(read(&path), "started by somebody else\nafter the replacement\n");
    }

    #[test]
    fn a_second_writer_on_the_same_file_appends_whole_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LOG_FILE_NAME);
        let mut a = RotatingFile::open(path.clone(), MAX_LOG_BYTES, flag(true)).unwrap();
        let mut b = RotatingFile::open(path.clone(), MAX_LOG_BYTES, flag(false)).unwrap();
        a.write_all(b"from a\n").unwrap();
        b.write_all(b"from b\n").unwrap();
        a.write_all(b"from a again\n").unwrap();
        assert_eq!(read(&path), "from a\nfrom b\nfrom a again\n");
    }
}

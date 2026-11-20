//! Console's own path completions (spec §4.8): the names in the directory of the word before the
//! cursor that continue it, read as the daemon's user from the kernel's last working directory.
//!
//! Only local directories are read (a lead decision, for security): a path on a server (UNC
//! `\\host\share`, `\\?\UNC\…`, a mapped network drive, an NFS, SMB, or automounted directory), a
//! device path, or a symbolic link or junction that leads to one is never opened
//! (`console_platform::localfs::open_local_directory`, which checks every directory on the
//! way before it looks up the next name, and lists the last one from the handle it opened). The working directory is what a program reported, and
//! the word is whatever was typed: opening such a path could authenticate the user to a server
//! a program chose, or wait as long as that server does. A local directory the user can read
//! leaks nothing: the user can list it anyway.
//!
//! A scan is bounded: at most one runs per surface ([`ScanSlots`]), it looks at no more than
//! [`MAX_SCANNED_ENTRIES`] names, and it stops when its completion's deadline passes
//! ([`Scan::stop`]): what it found by then is what the reply holds. It never holds a place in
//! the store's queue (it runs on a blocking thread of its own).

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use console_domain::completion::{
    CompletionItem, CompletionKind, CompletionRequest, CompletionSource,
};
use console_domain::env::EnvPath;
use console_domain::ids::SurfaceId;
use console_platform::localfs::open_local_directory;

/// Directory entries looked at for one path completion at most *(tunable)*.
pub const MAX_SCANNED_ENTRIES: usize = 4096;

/// Path completions offered at most *(tunable)*.
pub const MAX_PATH_ITEMS: usize = 256;

fn u32_len(len: usize) -> u32 {
    u32::try_from(len).unwrap_or(u32::MAX)
}

/// The surfaces whose path scan is still running: one at a time per surface, so a surface whose
/// directory is slow never gathers threads.
#[derive(Debug, Default, Clone)]
pub struct ScanSlots(Arc<Mutex<HashSet<SurfaceId>>>);

impl ScanSlots {
    /// The slot of `surface`, unless its last scan still runs.
    #[must_use]
    pub fn take(&self, surface: SurfaceId) -> Option<ScanSlot> {
        let mut running = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        running.insert(surface).then(|| ScanSlot { slots: self.clone(), surface })
    }

    /// Scans running now.
    #[must_use]
    pub fn running(&self) -> usize {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).len()
    }
}

/// A surface's running scan; the surface may scan again once it is dropped (the scan ended).
#[derive(Debug)]
pub struct ScanSlot {
    slots: ScanSlots,
    surface: SurfaceId,
}

impl Drop for ScanSlot {
    fn drop(&mut self) {
        self.slots.0.lock().unwrap_or_else(PoisonError::into_inner).remove(&self.surface);
    }
}

/// One path scan: the names found so far (and whether each is a directory), and whether to
/// stop.
#[derive(Debug, Default)]
pub struct Scan {
    found: Mutex<Vec<(String, bool)>>,
    stop: AtomicBool,
}

impl Scan {
    /// Asks the scan to stop at its next name (its deadline passed).
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    /// The names found so far.
    #[must_use]
    pub fn found(&self) -> Vec<(String, bool)> {
        self.found.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

/// The word before the cursor, split into the directory part as typed (through its last path
/// separator of this platform) and the start of the name.
fn split(before: &str) -> (&str, &str, &str) {
    let word = before.rsplit(char::is_whitespace).next().unwrap_or_default();
    let cut = word.rfind(std::path::is_separator).map_or(0, |at| at + 1);
    let (dir, typed) = word.split_at(cut);
    (word, dir, typed)
}

/// Scans the directory of the word before the cursor into `scan` (blocking). Returns whether it
/// finished: false when it was stopped. Paths of a WSL distribution are not read from the host.
pub fn scan(text: &CompletionRequest, cwd: Option<&EnvPath>, scan: &Scan) -> bool {
    let Some(EnvPath::Host(cwd)) = cwd else { return true };
    let (_, dir, typed) = split(&text.before);
    // An absolute directory replaces the working directory.
    // Listed from the handle the check opened: nothing can be swapped in between.
    let stopped = || scan.stop.load(Ordering::SeqCst);
    let Some(listing) = open_local_directory(&cwd.join(dir), &stopped) else {
        // Not local, not a directory, or the walk was stopped: a stopped scan did not finish.
        return !stopped();
    };
    for entry in listing.take(MAX_SCANNED_ENTRIES) {
        if scan.stop.load(Ordering::SeqCst) {
            return false;
        }
        let Ok(name) = entry.name.into_string() else { continue };
        let matches = name.get(..typed.len()).is_some_and(|head| head.eq_ignore_ascii_case(typed));
        // Hidden names only when asked for.
        if !matches || (typed.is_empty() && name.starts_with('.')) {
            continue;
        }
        // The type as the directory listing gives it: a link is not followed.
        let directory = entry.directory;
        scan.found.lock().unwrap_or_else(PoisonError::into_inner).push((name, directory));
    }
    true
}

/// The completion items of the names a scan found, sorted, at most [`MAX_PATH_ITEMS`]; and
/// whether some were left out.
#[must_use]
pub fn items(
    text: &CompletionRequest,
    mut names: Vec<(String, bool)>,
) -> (Vec<CompletionItem>, bool) {
    let (word, dir, _) = split(&text.before);
    // A directory ends with the separator the word uses.
    let separator = dir.chars().next_back().unwrap_or(std::path::MAIN_SEPARATOR);
    names.sort();
    let cut = names.len() > MAX_PATH_ITEMS;
    let items = names
        .into_iter()
        .take(MAX_PATH_ITEMS)
        .map(|(name, directory)| CompletionItem {
            text: if directory {
                format!("{dir}{name}{separator}")
            } else {
                format!("{dir}{name}")
            },
            replace_before: u32_len(word.len()),
            replace_after: 0,
            display: None,
            description: None,
            kind: Some(if directory { CompletionKind::Directory } else { CompletionKind::File }),
            source: CompletionSource::Path,
        })
        .filter(|item| item.validate().is_ok())
        .collect();
    (items, cut)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(before: &str) -> CompletionRequest {
        CompletionRequest { before: before.into(), after: String::new() }
    }

    fn complete(before: &str, cwd: &EnvPath) -> Vec<CompletionItem> {
        let found = Scan::default();
        assert!(scan(&request(before), Some(cwd), &found));
        items(&request(before), found.found()).0
    }

    #[test]
    fn path_completion_offers_the_names_that_continue_the_word() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::create_dir(dir.path().join("src").join("bin")).unwrap();
        std::fs::write(dir.path().join("Setup.ps1"), "").unwrap();
        std::fs::write(dir.path().join("server.log"), "").unwrap();
        std::fs::write(dir.path().join(".hidden"), "").unwrap();
        let cwd = EnvPath::Host(dir.path().to_path_buf());

        let items = complete("cat se", &cwd);
        let texts: Vec<&str> = items.iter().map(|i| i.text.as_str()).collect();
        assert_eq!(texts, ["Setup.ps1", "server.log"], "ASCII case is ignored");
        assert!(items.iter().all(|i| i.replace_before == 2 && i.source == CompletionSource::Path));

        let items = complete("cd s", &cwd);
        let dir_item = items.iter().find(|i| i.kind == Some(CompletionKind::Directory)).unwrap();
        assert_eq!(dir_item.text, format!("src{}", std::path::MAIN_SEPARATOR));

        let items = complete("ls src/b", &cwd);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].text, "src/bin/");
        assert_eq!(items[0].replace_before, 5);
        let applied = items[0].apply(&request("ls src/b")).unwrap();
        assert_eq!(applied.0, "ls src/bin/");

        // An absolute directory, and `..` on the way.
        let absolute = format!("ls {}/src/../src/b", dir.path().display());
        assert_eq!(complete(&absolute, &cwd).len(), 1);

        let all = complete("ls ", &cwd);
        assert!(all.iter().all(|i| !i.text.starts_with('.')), "hidden names only when asked");
        assert_eq!(complete("ls .", &cwd).len(), 1);
        let wsl = EnvPath::Wsl { distro: "Ubuntu".into(), path: "/home".into() };
        let none = Scan::default();
        assert!(scan(&request("ls "), Some(&wsl), &none));
        assert!(scan(&request("ls "), None, &none));
        assert!(none.found().is_empty());
    }

    #[test]
    fn a_typed_share_gets_no_items() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = EnvPath::Host(dir.path().to_path_buf());
        for typed in [r"dir \\server\share\", r"dir \\?\UNC\server\share\", "dir //server/share/"] {
            let found = Scan::default();
            assert!(scan(&request(typed), Some(&cwd), &found));
            assert!(found.found().is_empty(), "{typed}");
        }
    }

    #[test]
    fn a_stopped_scan_keeps_what_it_found() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..3 {
            std::fs::write(dir.path().join(format!("f{i}")), "").unwrap();
        }
        let cwd = EnvPath::Host(dir.path().to_path_buf());
        let stopped = Scan::default();
        stopped.stop();
        assert!(!scan(&request("ls f"), Some(&cwd), &stopped), "stopped at its first name");
        assert!(stopped.found().is_empty());
    }

    #[test]
    fn one_scan_runs_per_surface() {
        let slots = ScanSlots::default();
        let surface = SurfaceId::new();
        let slot = slots.take(surface).expect("free");
        assert!(slots.take(surface).is_none(), "its scan still runs");
        assert!(slots.take(SurfaceId::new()).is_some(), "another surface's may run");
        drop(slot);
        assert!(slots.take(surface).is_some());
        assert_eq!(slots.running(), 0, "every slot was dropped");
    }
}

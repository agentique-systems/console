//! Console's command history (spec §3.3, §4.8): every command submitted to any surface,
//! searchable and filterable by workspace, directory, and text.
//!
//! One [`HistoryEntry`] exists per run of a submitted command: running a cell again adds an
//! entry. The run of a Raw kernel (a Raw launch's one run, or the fallback run of a kernel whose
//! integration did not come up, spec §4.2) is no command and has none. Entries are kept by
//! the daemon (spec §2.2) within the store's retention (spec §10.5); the kernel adds each run's
//! text to the shell's own history itself (spec §4.8). [`HistoryQuery::matches`] defines what a
//! query selects, and [`comes_after`] where a page continues, so that the daemon's store and any
//! other reader agree.
//!
//! History holds only commands of surfaces that exist and are not ephemeral: deleting a surface
//! deletes its entries with it (spec §3.10 "Delete surface"), an ephemeral surface records none,
//! and a memory-only workspace's entries live in the daemon's memory only (spec §10.5: search
//! never returns deleted or ephemeral content).

use crate::env::{EnvPath, PathError};
use crate::ids::{RunId, SurfaceId, WorkspaceId};
use crate::limits::MAX_CELL_TEXT_BYTES;
use crate::run::RunStatus;
use crate::time::Timestamp;

/// Why a history entry or query was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum HistoryError {
    /// A command or filter text longer than [`MAX_CELL_TEXT_BYTES`].
    #[error("history text exceeds {MAX_CELL_TEXT_BYTES} bytes")]
    TooLong,
    /// A working directory or directory filter is not a valid path.
    #[error(transparent)]
    InvalidPath(PathError),
    /// The status does not agree with the start time: a started run has one, a queued run has
    /// none, and only an interrupted run ends without one; `Failed(0)` is `Succeeded`.
    #[error("status {0:?} does not match the start time")]
    StatusDoesNotMatch(RunStatus),
}

/// One submitted command (spec §3.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntry {
    /// The run it was submitted as.
    pub run: RunId,
    /// Exactly the submitted text (spec P-05).
    pub text: String,
    /// The surface it was submitted to.
    pub surface: SurfaceId,
    /// The workspace the surface was shown in when the command was submitted; `None` when it
    /// was shown in none. With several, the daemon records the one of the submitting view.
    pub workspace: Option<WorkspaceId>,
    /// The kernel's working directory when the run started; `None` before, or when the kernel
    /// did not report one.
    pub cwd: Option<EnvPath>,
    /// When the run started; `None` while it is queued, or when it never started.
    pub started_at: Option<Timestamp>,
    /// The run's status now (spec §3.4): the exit status once it finished.
    pub status: RunStatus,
}

impl HistoryEntry {
    /// Checks the bounds, the path, and that status and start time agree.
    pub fn validate(&self) -> Result<(), HistoryError> {
        if self.text.len() > MAX_CELL_TEXT_BYTES {
            return Err(HistoryError::TooLong);
        }
        if let Some(cwd) = &self.cwd {
            cwd.validate().map_err(HistoryError::InvalidPath)?;
        }
        let agrees = match self.status {
            RunStatus::Failed(0) => false,
            RunStatus::Queued => self.started_at.is_none(),
            RunStatus::Interrupted => true,
            RunStatus::Running
            | RunStatus::Succeeded
            | RunStatus::Failed(_)
            | RunStatus::Unknown => self.started_at.is_some(),
        };
        if agrees { Ok(()) } else { Err(HistoryError::StatusDoesNotMatch(self.status)) }
    }
}

/// How a text filter compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TextMatch {
    /// The command starts with the filter text (the input editor's "previous command starting
    /// with what I typed").
    Prefix,
    /// The command contains the filter text anywhere (search).
    Substring,
}

/// A filter on the command text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextFilter {
    /// The text to look for; empty matches every command.
    pub text: String,
    /// Prefix or substring.
    pub mode: TextMatch,
    /// ASCII letters match regardless of case; every other character matches only itself.
    pub ignore_case: bool,
}

impl TextFilter {
    /// Whether `command` matches.
    #[must_use]
    pub fn matches(&self, command: &str) -> bool {
        let (needle, haystack) = (self.text.as_bytes(), command.as_bytes());
        let same = |part: &[u8]| {
            if self.ignore_case { part.eq_ignore_ascii_case(needle) } else { part == needle }
        };
        match self.mode {
            TextMatch::Prefix => haystack.get(..needle.len()).is_some_and(same),
            // Byte windows of valid UTF-8 equal to a valid UTF-8 needle start and end on
            // character boundaries, so this is a substring of characters.
            TextMatch::Substring => needle.is_empty() || haystack.windows(needle.len()).any(same),
        }
    }
}

/// What a history query selects (spec §3.3 "filterable by workspace and directory"). Every
/// filter that is set must match; with none set, every entry matches.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HistoryQuery {
    /// Only entries recorded for this workspace.
    pub workspace: Option<WorkspaceId>,
    /// Only entries whose working directory is this one (equal as [`EnvPath`] values, so a
    /// path of another environment never matches).
    pub directory: Option<EnvPath>,
    /// Only entries whose text matches.
    pub text: Option<TextFilter>,
}

impl HistoryQuery {
    /// Checks the filter text's bound and the directory.
    pub fn validate(&self) -> Result<(), HistoryError> {
        if self.text.as_ref().is_some_and(|filter| filter.text.len() > MAX_CELL_TEXT_BYTES) {
            return Err(HistoryError::TooLong);
        }
        if let Some(directory) = &self.directory {
            directory.validate().map_err(HistoryError::InvalidPath)?;
        }
        Ok(())
    }

    /// Whether the query selects `entry`.
    #[must_use]
    pub fn matches(&self, entry: &HistoryEntry) -> bool {
        self.workspace.is_none_or(|workspace| entry.workspace == Some(workspace))
            && self.directory.as_ref().is_none_or(|directory| entry.cwd.as_ref() == Some(directory))
            && self.text.as_ref().is_none_or(|filter| filter.matches(&entry.text))
    }
}

/// Whether the entry of `run` belongs on a page that continues after `after` (newest first): its
/// run ID is lower than `after` in ID order (the order of submission for UUIDv7 IDs), whether or
/// not the entry `after` names still exists. Without `after`, every entry does.
#[must_use]
pub fn comes_after(run: RunId, after: Option<RunId>) -> bool {
    after.is_none_or(|after| run < after)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn pages_continue_by_comparison_even_after_a_deletion() {
        // UUIDv7 IDs created one after the other grow (spec §2.4).
        let runs: Vec<RunId> = (0..5).map(|_| RunId::new()).collect();
        assert!(runs.windows(2).all(|pair| pair[0] < pair[1]));
        let page: Vec<RunId> =
            runs.iter().rev().copied().filter(|run| comes_after(*run, Some(runs[3]))).collect();
        assert_eq!(page, vec![runs[2], runs[1], runs[0]]);
        // The entry `after` names was deleted meanwhile: the next page is the same.
        let rest: Vec<RunId> = runs.iter().copied().filter(|run| *run != runs[3]).collect();
        let again: Vec<RunId> =
            rest.iter().rev().copied().filter(|run| comes_after(*run, Some(runs[3]))).collect();
        assert_eq!(again, page);
        assert!(runs.iter().all(|run| comes_after(*run, None)));
    }

    fn entry(text: &str) -> HistoryEntry {
        HistoryEntry {
            run: RunId::new(),
            text: text.into(),
            surface: SurfaceId::new(),
            workspace: None,
            cwd: Some(EnvPath::Host(PathBuf::from("C:\\src"))),
            started_at: Some(Timestamp(5)),
            status: RunStatus::Succeeded,
        }
    }

    fn filter(text: &str, mode: TextMatch, ignore_case: bool) -> TextFilter {
        TextFilter { text: text.into(), mode, ignore_case }
    }

    #[test]
    fn text_filters_match_prefixes_and_substrings() {
        let prefix = filter("git", TextMatch::Prefix, false);
        assert!(prefix.matches("git status"));
        assert!(!prefix.matches("Git status"));
        assert!(!prefix.matches("echo git"));
        assert!(!prefix.matches("gi"));
        assert!(filter("GIT", TextMatch::Prefix, true).matches("git status"));
        let anywhere = filter("Stat", TextMatch::Substring, true);
        assert!(anywhere.matches("git status") && anywhere.matches("Get-STATUS"));
        assert!(!filter("Stat", TextMatch::Substring, false).matches("git status"));
        // Case is folded for ASCII letters only.
        assert!(!filter("É", TextMatch::Substring, true).matches("café"));
        assert!(filter("é", TextMatch::Substring, true).matches("café"));
        for mode in [TextMatch::Prefix, TextMatch::Substring] {
            assert!(filter("", mode, false).matches(""), "empty matches everything");
            assert!(filter("", mode, true).matches("anything"));
        }
    }

    #[test]
    fn a_query_matches_when_every_filter_does() {
        let workspace = WorkspaceId::new();
        let src = EnvPath::Host(PathBuf::from("C:\\src"));
        let mut e = entry("cargo test");
        assert!(HistoryQuery::default().matches(&e));
        let query = HistoryQuery {
            workspace: Some(workspace),
            directory: Some(src.clone()),
            text: Some(filter("cargo", TextMatch::Prefix, false)),
        };
        assert!(!query.matches(&e), "recorded for no workspace");
        e.workspace = Some(workspace);
        assert!(query.matches(&e));
        e.cwd = Some(EnvPath::Wsl { distro: "Ubuntu".into(), path: "/mnt/c/src".into() });
        assert!(!query.matches(&e), "another environment's path is another directory");
        e.cwd = Some(src);
        e.text = "make".into();
        assert!(!query.matches(&e));
    }

    #[test]
    fn entries_and_queries_are_validated() {
        assert_eq!(entry("ls").validate(), Ok(()));
        let long = entry(&"x".repeat(MAX_CELL_TEXT_BYTES + 1));
        assert_eq!(long.validate(), Err(HistoryError::TooLong));
        let queued = HistoryEntry { status: RunStatus::Queued, started_at: None, ..entry("ls") };
        assert_eq!(queued.validate(), Ok(()));
        let lost = HistoryEntry { status: RunStatus::Interrupted, started_at: None, ..entry("ls") };
        assert_eq!(lost.validate(), Ok(()), "a run whose kernel was lost before it started");
        for bad in [
            HistoryEntry { started_at: None, ..entry("ls") },
            HistoryEntry { status: RunStatus::Queued, ..entry("ls") },
            HistoryEntry { status: RunStatus::Failed(0), ..entry("ls") },
        ] {
            assert!(matches!(bad.validate(), Err(HistoryError::StatusDoesNotMatch(_))), "{bad:?}");
        }
        let bad_path =
            HistoryEntry { cwd: Some(EnvPath::Host(PathBuf::from("a\u{1b}b"))), ..entry("ls") };
        assert!(matches!(bad_path.validate(), Err(HistoryError::InvalidPath(_))));
        let query = HistoryQuery {
            text: Some(filter(&"x".repeat(MAX_CELL_TEXT_BYTES + 1), TextMatch::Substring, false)),
            ..HistoryQuery::default()
        };
        assert_eq!(query.validate(), Err(HistoryError::TooLong));
    }
}

//! Runs: executions of command cells (spec §2.1 "Run", §2.5, §3.4, §3.6).
//!
//! A run moves through `Queued → Running → finished` (`Succeeded`, `Failed`, `Interrupted`,
//! `Unknown`). A run handed to a kernel that was lost before the run reported its start ends as
//! `Interrupted` without ever running. A finished run is immutable (spec P-06): only its output
//! may be removed, by retention or an explicit clear (spec §3.10, §10.3), and the user may mark
//! it ([`RunMarks`]).

use crate::env::{EnvPath, PathError};
use crate::ids::{CellId, KernelSessionId, RunId};
use crate::limits::MAX_CELL_TEXT_BYTES;
use crate::output::OutputSize;
use crate::time::Timestamp;

/// Who asked for a run (spec §2.5 `RunOrigin`, §3.4 "a visible marker if it came from a
/// runbook").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RunOrigin {
    /// The user, from the input editor or a cell action.
    User,
    /// The run executes text taken from a runbook that the user neither ran nor edited: the
    /// first run of an imported cell (spec §3.4 marker, §3.7, §12.2 "imported cells are
    /// marked"). [`crate::document::Document::run_cell`] gives it to such a run whatever it is
    /// asked for.
    Runbook,
}

/// The user's marks on a run (spec §3.4 "pin run, bookmark"). Pinned and bookmarked runs keep
/// their output longest: retention prunes them last (spec §10.3). The only change a finished run
/// allows besides removing its output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct RunMarks {
    /// Pinned.
    pub pinned: bool,
    /// Bookmarked.
    pub bookmarked: bool,
}

impl RunMarks {
    /// Whether either mark is set: retention prunes the run last.
    #[must_use]
    pub fn any(self) -> bool {
        self.pinned || self.bookmarked
    }
}

/// The status of a run (spec §2.5, §3.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RunStatus {
    /// Waiting for the kernel.
    Queued,
    /// Started; live.
    Running,
    /// Exit status 0.
    Succeeded,
    /// Non-zero exit status.
    Failed(i32),
    /// Ended by the user's interrupt, or by kernel loss (spec §4.5 rule 3).
    Interrupted,
    /// The kernel cannot report exit status (cmd; Raw level).
    Unknown,
}

impl RunStatus {
    /// The status for an exit status the shell reported: 0 is `Succeeded`, anything else
    /// `Failed`.
    #[must_use]
    pub fn from_exit_code(code: i32) -> Self {
        if code == 0 { RunStatus::Succeeded } else { RunStatus::Failed(code) }
    }

    /// True for the four final statuses.
    #[must_use]
    pub fn is_finished(self) -> bool {
        !matches!(self, RunStatus::Queued | RunStatus::Running)
    }
}

/// Why a run record is inconsistent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RunError {
    /// `Failed(0)`: exit status 0 is `Succeeded`.
    #[error("a failed run needs a non-zero exit status")]
    FailedWithZero,
    /// The submitted text is longer than [`MAX_CELL_TEXT_BYTES`].
    #[error("submitted text exceeds {MAX_CELL_TEXT_BYTES} bytes")]
    TextTooLong,
    /// Fields that the status does not allow: an execution number, start or end time, working
    /// directory, output, or the interactive flag before the run started; a missing one after.
    #[error("fields do not match the status {0:?}")]
    FieldsDoNotMatchStatus(RunStatus),
    /// The run ended before it started.
    #[error("the run ends before it starts")]
    EndsBeforeStart,
    /// Execution numbers start at 1.
    #[error("execution number 0")]
    ZeroExecutionNumber,
    /// The output size is inconsistent.
    #[error("invalid output size")]
    BadOutputSize,
    /// A working directory is not a valid path.
    #[error(transparent)]
    InvalidPath(PathError),
}

/// One execution of a command cell (spec §2.1, §2.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    /// Identity.
    pub id: RunId,
    /// The command cell this run belongs to.
    pub cell: CellId,
    /// The kernel session it was submitted to.
    pub kernel_session: KernelSessionId,
    /// Position in its kernel session's order of execution, from 1 (spec §3.6). `None` until
    /// the run starts, and for a run that never started.
    pub execution_number: Option<u64>,
    /// Exactly what the kernel was given (spec P-05). Empty for the run of a Raw-level kernel,
    /// which is given no text (spec §4.2).
    pub submitted_text: String,
    /// Who asked for the run.
    pub origin: RunOrigin,
    /// Boundaries and exit status are verified: they come from markers carrying this run's
    /// single-use token (spec §4.9). Set when the run starts; `false` before.
    pub verified: bool,
    /// Status.
    pub status: RunStatus,
    /// When the kernel reported the start.
    pub started_at: Option<Timestamp>,
    /// When the run ended.
    pub ended_at: Option<Timestamp>,
    /// The kernel's working directory when the run started.
    pub cwd_before: Option<EnvPath>,
    /// The kernel's working directory when the run ended.
    pub cwd_after: Option<EnvPath>,
    /// Size of the run's output (spec §7.4).
    pub output: OutputSize,
    /// The run used the alternate screen (spec §3.5, §5.4).
    pub interactive: bool,
    /// Bytes of type-ahead the kernel discarded right before this run started: terminal input
    /// the previous program never read, which never becomes input to this run (spec §4.4 item
    /// 4). Set when the run starts, so that clients can report it with this run; 0 before.
    pub type_ahead_discarded: u64,
    /// The user's marks, on a run of any status.
    pub marks: RunMarks,
}

impl Run {
    /// A new queued run of `text` in `cell`, submitted to `kernel_session`.
    pub fn queued(
        id: RunId,
        cell: CellId,
        kernel_session: KernelSessionId,
        text: String,
        origin: RunOrigin,
    ) -> Result<Run, RunError> {
        let run = Run {
            id,
            cell,
            kernel_session,
            execution_number: None,
            submitted_text: text,
            origin,
            verified: false,
            status: RunStatus::Queued,
            started_at: None,
            ended_at: None,
            cwd_before: None,
            cwd_after: None,
            output: OutputSize::default(),
            interactive: false,
            type_ahead_discarded: 0,
            marks: RunMarks::default(),
        };
        run.validate()?;
        Ok(run)
    }

    /// True once the run has a final status.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.status.is_finished()
    }

    /// True when the run never started: queued, or ended without a start.
    #[must_use]
    pub fn never_started(&self) -> bool {
        self.started_at.is_none()
    }

    /// Checks that the fields agree with the status:
    ///
    /// * queued: no execution number, times, working directories, output, interactive flag, or
    ///   discarded type-ahead;
    /// * running: execution number and start time, no end;
    /// * finished after a start: execution number, start time, and end time no earlier;
    /// * finished without a start: only `Interrupted`, with an end time and nothing else.
    pub fn validate(&self) -> Result<(), RunError> {
        if self.status == RunStatus::Failed(0) {
            return Err(RunError::FailedWithZero);
        }
        if self.submitted_text.len() > MAX_CELL_TEXT_BYTES {
            return Err(RunError::TextTooLong);
        }
        if self.execution_number == Some(0) {
            return Err(RunError::ZeroExecutionNumber);
        }
        for cwd in [&self.cwd_before, &self.cwd_after].into_iter().flatten() {
            cwd.validate().map_err(RunError::InvalidPath)?;
        }
        if !self.output.is_valid() {
            return Err(RunError::BadOutputSize);
        }
        let mismatch = Err(RunError::FieldsDoNotMatchStatus(self.status));
        let untouched = self.execution_number.is_none()
            && self.started_at.is_none()
            && self.cwd_before.is_none()
            && self.cwd_after.is_none()
            && self.output == OutputSize::default()
            && !self.interactive
            && !self.verified
            && self.type_ahead_discarded == 0;
        match self.status {
            RunStatus::Queued => {
                if !untouched || self.ended_at.is_some() {
                    return mismatch;
                }
            }
            RunStatus::Running => {
                if self.execution_number.is_none()
                    || self.started_at.is_none()
                    || self.ended_at.is_some()
                    || self.cwd_after.is_some()
                {
                    return mismatch;
                }
            }
            _ => {
                let Some(ended) = self.ended_at else { return mismatch };
                match self.started_at {
                    None if self.status == RunStatus::Interrupted && untouched => {}
                    None => return mismatch,
                    Some(started) => {
                        if self.execution_number.is_none() {
                            return mismatch;
                        }
                        if ended < started {
                            return Err(RunError::EndsBeforeStart);
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn queued() -> Run {
        Run::queued(
            RunId::new(),
            CellId::new(),
            KernelSessionId::new(),
            "git status".into(),
            RunOrigin::User,
        )
        .unwrap()
    }

    fn running() -> Run {
        Run {
            status: RunStatus::Running,
            execution_number: Some(1),
            started_at: Some(Timestamp(1_000)),
            cwd_before: Some(EnvPath::Host(PathBuf::from("C:\\src"))),
            verified: true,
            ..queued()
        }
    }

    #[test]
    fn exit_codes_map_to_statuses() {
        assert_eq!(RunStatus::from_exit_code(0), RunStatus::Succeeded);
        assert_eq!(RunStatus::from_exit_code(101), RunStatus::Failed(101));
        assert_eq!(RunStatus::from_exit_code(-1), RunStatus::Failed(-1));
        assert!(!RunStatus::Queued.is_finished() && !RunStatus::Running.is_finished());
        assert!(RunStatus::Unknown.is_finished());
    }

    #[test]
    fn a_queued_run_has_nothing_but_its_text() {
        let run = queued();
        assert_eq!(run.validate(), Ok(()));
        assert!(run.never_started());
        for broken in [
            Run { execution_number: Some(1), ..queued() },
            Run { started_at: Some(Timestamp(1)), ..queued() },
            Run { ended_at: Some(Timestamp(1)), ..queued() },
            Run { verified: true, ..queued() },
            Run { output: OutputSize { lines: 1, ..OutputSize::default() }, ..queued() },
            Run { type_ahead_discarded: 3, ..queued() },
        ] {
            assert_eq!(broken.validate(), Err(RunError::FieldsDoNotMatchStatus(RunStatus::Queued)));
        }
    }

    #[test]
    fn running_and_finished_runs_carry_their_number_and_times() {
        assert_eq!(running().validate(), Ok(()));
        assert_eq!(Run { type_ahead_discarded: 12, ..running() }.validate(), Ok(()));
        assert!(Run { execution_number: None, ..running() }.validate().is_err());
        assert_eq!(
            Run { execution_number: Some(0), ..running() }.validate(),
            Err(RunError::ZeroExecutionNumber)
        );
        let done =
            Run { status: RunStatus::Succeeded, ended_at: Some(Timestamp(2_000)), ..running() };
        assert_eq!(done.validate(), Ok(()));
        assert!(done.is_finished());
        let early = Run { ended_at: Some(Timestamp(999)), ..done.clone() };
        assert_eq!(early.validate(), Err(RunError::EndsBeforeStart));
        assert!(Run { ended_at: None, ..done }.validate().is_err());
        let zero =
            Run { status: RunStatus::Failed(0), ended_at: Some(Timestamp(2_000)), ..running() };
        assert_eq!(zero.validate(), Err(RunError::FailedWithZero));
    }

    #[test]
    fn only_an_interrupted_run_can_end_without_starting() {
        // A run handed to a kernel that was lost before the start marker (spec §4.5 rule 3).
        let lost = Run { status: RunStatus::Interrupted, ended_at: Some(Timestamp(5)), ..queued() };
        assert_eq!(lost.validate(), Ok(()));
        assert!(lost.never_started());
        let claimed =
            Run { status: RunStatus::Succeeded, ended_at: Some(Timestamp(5)), ..queued() };
        assert!(claimed.validate().is_err());
    }

    #[test]
    fn submitted_text_is_bounded() {
        let long = "x".repeat(MAX_CELL_TEXT_BYTES + 1);
        let err =
            Run::queued(RunId::new(), CellId::new(), KernelSessionId::new(), long, RunOrigin::User);
        assert_eq!(err, Err(RunError::TextTooLong));
    }
}

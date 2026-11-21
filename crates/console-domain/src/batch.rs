//! Run batches: run all, run from here, run selection (spec §3.6, F-026).
//!
//! A batch queues one run of each of its cells, in order, in one transaction. It stops at the
//! first run that is interrupted, and, unless the user chose "continue on failure", at the first
//! that fails: the runs of the batch after it that have not started are withdrawn, in the same
//! transaction as that run's end, so the kernel is never handed one of them
//! ([`RunBatch::finished`]). An interrupted run always stops its batch (spec §3.4: `Interrupted`
//! is the user's interrupt, or the kernel's loss, which ends the queue anyway): continuing on
//! failure never makes a batch the user interrupted run on. The daemon keeps the batch with its
//! runs; a client's stand-in daemon follows the same rule.

use std::collections::BTreeSet;

use crate::ids::RunId;
use crate::limits::MAX_BATCH_CELLS;
use crate::run::RunStatus;

/// Why a batch cannot be formed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BatchError {
    /// No run, or more than [`MAX_BATCH_CELLS`].
    #[error("a batch holds 1 to {MAX_BATCH_CELLS} runs")]
    Size,
    /// A run is listed twice.
    #[error("a run is listed twice")]
    Duplicate,
}

/// Whether a run that ended with `status` stops its batch (spec §3.6): an interrupted run always
/// (the user's interrupt: `interrupt_run`, or a Ctrl-C key that ended the run, host.md "Interrupt
/// and input"), a failed one unless the batch continues on failure. `Succeeded` and `Unknown` (a
/// kernel that reports no status) go on.
#[must_use]
pub fn stops_batch(status: RunStatus, continue_on_failure: bool) -> bool {
    match status {
        RunStatus::Interrupted => true,
        RunStatus::Failed(_) => !continue_on_failure,
        _ => false,
    }
}

/// One batch: its runs in the order they were queued, and its rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunBatch {
    runs: Vec<RunId>,
    continue_on_failure: bool,
    stopped: bool,
}

impl RunBatch {
    /// A batch of `runs`, in the order they were queued: 1 to [`MAX_BATCH_CELLS`] distinct runs.
    pub fn new(runs: Vec<RunId>, continue_on_failure: bool) -> Result<Self, BatchError> {
        if runs.is_empty() || runs.len() > MAX_BATCH_CELLS {
            return Err(BatchError::Size);
        }
        let distinct: BTreeSet<RunId> = runs.iter().copied().collect();
        if distinct.len() != runs.len() {
            return Err(BatchError::Duplicate);
        }
        Ok(Self { runs, continue_on_failure, stopped: false })
    }

    /// The runs, in the order they were queued.
    #[must_use]
    pub fn runs(&self) -> &[RunId] {
        &self.runs
    }

    /// Whether the batch runs on after a failure.
    #[must_use]
    pub fn continue_on_failure(&self) -> bool {
        self.continue_on_failure
    }

    /// Whether a run of the batch stopped it.
    #[must_use]
    pub fn stopped(&self) -> bool {
        self.stopped
    }

    /// Whether `run` belongs to the batch.
    #[must_use]
    pub fn contains(&self, run: RunId) -> bool {
        self.runs.contains(&run)
    }

    /// A run of the batch ended with `status`. Returns the runs to withdraw, in the same
    /// transaction: when it stops the batch ([`stops_batch`]), every run of the batch queued
    /// after it (the caller withdraws those that have not started; a run that started meanwhile,
    /// which sequential execution rules out, ends as it ends). Nothing for a run of another
    /// batch, for a run that does not stop it, or once the batch has stopped.
    pub fn finished(&mut self, run: RunId, status: RunStatus) -> Vec<RunId> {
        let Some(at) = self.runs.iter().position(|r| *r == run) else { return Vec::new() };
        if self.stopped || !stops_batch(status, self.continue_on_failure) {
            return Vec::new();
        }
        self.stopped = true;
        self.runs[at + 1..].to_vec()
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn runs(n: usize) -> Vec<RunId> {
        (0..n).map(|_| RunId::new()).collect()
    }

    #[test]
    fn a_batch_is_bounded_and_lists_each_run_once() {
        assert_eq!(RunBatch::new(Vec::new(), false), Err(BatchError::Size));
        assert_eq!(RunBatch::new(runs(MAX_BATCH_CELLS + 1), false), Err(BatchError::Size));
        let one = RunId::new();
        assert_eq!(RunBatch::new(vec![one, one], false), Err(BatchError::Duplicate));
        assert!(RunBatch::new(runs(MAX_BATCH_CELLS), true).is_ok());
    }

    #[test]
    fn it_stops_at_the_first_failure_or_interrupt() {
        // Scenario I: three blocks, the second fails; the third never runs.
        let ids = runs(3);
        let mut batch = RunBatch::new(ids.clone(), false).unwrap();
        assert_eq!(batch.finished(ids[0], RunStatus::Succeeded), Vec::<RunId>::new());
        assert_eq!(batch.finished(ids[1], RunStatus::Failed(1)), vec![ids[2]]);
        assert!(batch.stopped());
        assert_eq!(batch.finished(ids[2], RunStatus::Interrupted), Vec::<RunId>::new());
        let mut batch = RunBatch::new(ids.clone(), false).unwrap();
        assert_eq!(batch.finished(ids[0], RunStatus::Unknown), Vec::<RunId>::new(), "cmd");
        assert_eq!(batch.finished(ids[1], RunStatus::Interrupted), vec![ids[2]]);
        let mut onward = RunBatch::new(ids.clone(), true).unwrap();
        assert_eq!(onward.finished(ids[0], RunStatus::Failed(2)), Vec::<RunId>::new());
        assert_eq!(batch.finished(RunId::new(), RunStatus::Failed(1)), Vec::<RunId>::new());
        // Continuing on failure never runs on past the user's interrupt.
        assert_eq!(onward.finished(ids[1], RunStatus::Interrupted), vec![ids[2]]);
        assert!(onward.stopped());
    }

    fn status() -> impl Strategy<Value = RunStatus> {
        prop_oneof![
            Just(RunStatus::Succeeded),
            (1i32..300).prop_map(RunStatus::Failed),
            Just(RunStatus::Interrupted),
            Just(RunStatus::Unknown),
        ]
    }

    proptest! {
        /// Runs end in order (one kernel runs one at a time, spec §3.6); a withdrawn run never
        /// ends. Exactly the runs after the first interrupt, or the first failure unless the batch
        /// continues on failure, are withdrawn, and none is withdrawn twice.
        #[test]
        fn exactly_the_runs_after_the_first_failure_are_withdrawn(
            statuses in proptest::collection::vec(status(), 1..40),
            continue_on_failure in any::<bool>(),
        ) {
            let ids = runs(statuses.len());
            let mut batch = RunBatch::new(ids.clone(), continue_on_failure).unwrap();
            let mut withdrawn: Vec<RunId> = Vec::new();
            let mut ended = 0usize;
            for (run, status) in ids.iter().zip(&statuses) {
                if withdrawn.contains(run) {
                    continue;
                }
                ended += 1;
                withdrawn.extend(batch.finished(*run, *status));
            }
            let first_stop = statuses.iter().position(|s| match s {
                RunStatus::Interrupted => true,
                RunStatus::Failed(_) => !continue_on_failure,
                _ => false,
            });
            match first_stop {
                Some(at) => {
                    prop_assert_eq!(&withdrawn, &ids[at + 1..].to_vec());
                    prop_assert_eq!(ended, at + 1);
                    prop_assert!(batch.stopped());
                }
                None => {
                    prop_assert!(withdrawn.is_empty());
                    prop_assert_eq!(ended, ids.len());
                }
            }
        }
    }
}

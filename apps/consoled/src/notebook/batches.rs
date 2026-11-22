//! Run batches (spec §3.6 run all, run from here, run selection, F-026; client.md "Run
//! batches"; `console_domain::batch`).
//!
//! `run_cells` queues one run of each cell in one transaction (`super::requests`) and keeps the
//! batch, in memory and in the store, while a run of it is queued or running. When a run of a
//! batch ends `INTERRUPTED`, or `FAILED` unless the batch continues on failure, every later run
//! of the batch that the kernel has not been handed is withdrawn in the same plan as that end,
//! before the next run is handed over ([`Notebook::batch_run_ended`]): the kernel runs one run
//! at a time and the daemon hands the next one only after the end of the one before is
//! committed, so no withdrawn run ever reaches it, also across a daemon restart. A batch none of
//! whose runs is queued or running any more is forgotten and deleted from the store in the plan
//! that made it so ([`Notebook::settle_batches`]).

use console_domain::ids::{KernelSessionId, RunId};
use console_domain::run::RunStatus;

use super::{KernelEntry, Notebook, Now, Plan};
use crate::storage::Write;

impl Notebook {
    /// A run of `kernel` ended with `status`; its end is in `plan`. The batches it stops withdraw
    /// their later runs that the kernel was not handed, in the same plan (see the module
    /// documentation); then the batches that are done are settled.
    pub(super) fn batch_run_ended(
        &mut self,
        kernel: KernelSessionId,
        run: RunId,
        status: RunStatus,
        plan: &mut Plan,
        now: Now,
    ) {
        let mut withdrawn = Vec::new();
        for batch in self.batches.values_mut() {
            let document = batch.document;
            withdrawn.extend(batch.rule.finished(run, status).into_iter().map(|r| (document, r)));
        }
        for (document, later) in withdrawn {
            let queued = self
                .kernel(kernel)
                .is_some_and(|k| k.session().queued().any(|queued| queued == later));
            if !queued {
                // Cancelled meanwhile, or of another kernel session (a restart's): not queued
                // here, nothing to withdraw.
                continue;
            }
            if let Some(KernelEntry::Live(live)) = self.kernels.get_mut(&kernel)
                && let Err(error) = live.session_mut().cancel(later)
            {
                tracing::warn!(%later, %error, "a run of a stopped batch stays queued");
                continue;
            }
            match self.change_document(plan, document, |doc| doc.remove_run(later)) {
                Ok(()) => {
                    plan.write(Write::HistoryFinished(later, RunStatus::Interrupted, now.wall))
                }
                Err(error) => {
                    tracing::warn!(%later, %error, "a run of a stopped batch was not withdrawn")
                }
            }
        }
        self.settle_batches(plan);
    }

    /// Forgets the batches none of whose runs is queued or running any more, and deletes them
    /// from the store in `plan`.
    pub(super) fn settle_batches(&mut self, plan: &mut Plan) {
        let done: Vec<RunId> = self
            .batches
            .iter()
            .filter(|(_, batch)| {
                let document = self.documents.get(&batch.document);
                !batch.rule.runs().iter().any(|run| {
                    document.and_then(|doc| doc.run(*run)).is_some_and(|run| !run.is_finished())
                })
            })
            .map(|(first, _)| *first)
            .collect();
        for first in done {
            self.batches.remove(&first);
            plan.write(Write::DeleteBatch(first));
        }
    }
}

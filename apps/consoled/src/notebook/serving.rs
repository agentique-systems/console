//! What the serving layer (`crate::hub`, module `serving`) changes in the notebook: a kernel
//! session's terminal size, when its size authority's size is applied (spec §7.6).

use console_domain::ids::KernelSessionId;
use console_domain::kernel::TerminalSize;
use console_protocol::host::HostCommand;

use super::kernels::HostPhase;
use super::{Effect, HostRequest, KernelEntry, Notebook, Plan};
use crate::storage::Write;

impl Notebook {
    /// The terminal size of a live kernel session: the record is updated and published, and
    /// the host is told after the commit, behind everything queued before it. A restart's
    /// successor that waits for its predecessor's end is neither stored nor started yet: it
    /// takes the size in memory, and is stored and launched with it when it starts. `None` when
    /// the session is not live or already has this size.
    pub fn resize_kernel(&mut self, id: KernelSessionId, size: TerminalSize) -> Option<Plan> {
        let Some(KernelEntry::Live(kernel)) = self.kernels.get_mut(&id) else { return None };
        if !kernel.session().state().is_live() || kernel.session().size() == size {
            return None;
        }
        kernel.session_mut().resize(size);
        let record = kernel.record();
        let deferred = kernel.phase() == HostPhase::Deferred;
        self.publish_kernel(record.info.clone());
        if deferred {
            return None;
        }
        let mut plan = Plan::default();
        plan.write(Write::UpdateKernel(record));
        let request = HostRequest::Command(HostCommand::Resize(size));
        plan.effect(Effect::Host { kernel: id, request });
        Some(plan)
    }

    /// The terminal size of a live kernel session.
    #[must_use]
    pub fn kernel_size(&self, id: KernelSessionId) -> Option<TerminalSize> {
        self.kernel(id).map(|kernel| kernel.session().size())
    }
}

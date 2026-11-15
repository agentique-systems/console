//! The way session state travels from the session worker threads to the hub (spec §6.2,
//! §6.3): a short queue and a wake-up, never the hub's lock.
//!
//! A worker pushes every `SessionInfo` its sink is told; the daemon's pump task takes them
//! on the runtime thread and hands them to the hub, which fans them out as `SessionEvent`
//! frames. A burst of changes that keep the lifecycle state (a program that sets its title
//! again and again) is coalesced into the latest one, so the queue holds at most a few
//! entries per session whatever a program does; every change of state is kept.

use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};

use console_domain::TerminalSessionId;
use console_mux::session::SessionInfo;
use tokio::sync::Notify;

/// The queue between the session workers and the hub.
#[derive(Debug, Default)]
pub struct EventQueue {
    queue: Mutex<VecDeque<SessionInfo>>,
    /// Sessions whose sink was lost; at most one entry per sink that panicked.
    lost: Mutex<Vec<TerminalSessionId>>,
    wake: Notify,
}

impl EventQueue {
    /// Queues a session's new state. Never blocks for longer than a short critical section.
    pub fn push(&self, info: &SessionInfo) {
        let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        // The session's last entry, if it is in the same state: only the latest of a run of
        // changes without a new state is kept, in the place of the run's first change. Other
        // sessions' entries in between do not matter, so the queue holds at most one entry
        // per state per session.
        let same = queue
            .iter()
            .rposition(|queued| queued.id == info.id)
            .filter(|at| queue[*at].state == info.state);
        match same {
            Some(at) => queue[at] = info.clone(),
            None => queue.push_back(info.clone()),
        }
        drop(queue);
        self.wake.notify_one();
    }

    /// A session's sink panicked and was retired by the runtime: the hub attaches a new one.
    pub fn sink_lost(&self, session: TerminalSessionId) {
        self.lost.lock().unwrap_or_else(PoisonError::into_inner).push(session);
        self.wake.notify_one();
    }

    /// Takes the sessions whose sink was lost.
    pub fn take_lost(&self) -> Vec<TerminalSessionId> {
        std::mem::take(&mut *self.lost.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Takes everything queued, in order.
    pub fn take(&self) -> Vec<SessionInfo> {
        let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        queue.drain(..).collect()
    }

    /// Entries waiting right now.
    pub fn len(&self) -> usize {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner).len()
    }

    /// Whether nothing waits.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Completes when something was queued since the last call.
    pub async fn wait(&self) {
        self.wake.notified().await;
    }
}

#[cfg(test)]
mod tests {
    use console_domain::{DocumentId, ExitStatus, SessionState, TerminalSessionId};
    use console_mux::session::SessionVerification;
    use console_terminal::Modes;

    use super::*;

    fn info(id: TerminalSessionId, state: SessionState, title: &str) -> SessionInfo {
        SessionInfo {
            id,
            document: DocumentId::new(),
            state,
            failure: None,
            launch: None,
            pid: None,
            size: (80, 24),
            title: Some(title.to_owned()),
            cwd: None,
            modes: Modes::default(),
            verification: SessionVerification::Unavailable,
            output_incomplete: false,
            terminal_held: false,
            processes_at_end: None,
            memory_limited: false,
            sink_failed: false,
        }
    }

    #[test]
    fn changes_without_a_new_state_are_coalesced_and_states_are_kept() {
        let queue = EventQueue::default();
        let (a, b) = (TerminalSessionId::new(), TerminalSessionId::new());
        queue.push(&info(a, SessionState::Creating, "0"));
        queue.push(&info(a, SessionState::Running, "1"));
        for n in 2..1000 {
            queue.push(&info(a, SessionState::Running, &n.to_string()));
        }
        queue.push(&info(b, SessionState::Running, "b"));
        queue.push(&info(a, SessionState::Running, "late"));
        queue.push(&info(a, SessionState::Exited(ExitStatus::Code(0)), "end"));
        let taken: Vec<(TerminalSessionId, SessionState, String)> = queue
            .take()
            .into_iter()
            .map(|info| (info.id, info.state, info.title.unwrap_or_default()))
            .collect();
        assert_eq!(
            taken,
            [
                (a, SessionState::Creating, "0".to_owned()),
                // Merged across another session's entry: interleaved sessions cannot grow
                // the queue either.
                (a, SessionState::Running, "late".to_owned()),
                (b, SessionState::Running, "b".to_owned()),
                (a, SessionState::Exited(ExitStatus::Code(0)), "end".to_owned()),
            ]
        );
        assert!(queue.is_empty());
    }
}

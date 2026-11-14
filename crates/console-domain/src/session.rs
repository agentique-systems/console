//! Terminal-session state machine (spec §6.2).
//!
//! ```text
//! Creating ──fail──▶ Failed
//!    └──ok──▶ Running ◀── any number of attach/detach
//!               ├── child exited ──────────────▶ Exited(status)
//!               ├── terminate requested ─▶ Terminating ─▶ Exited(signal)
//!               └── daemon lost the PTY ──────▶ Lost
//! ```
//!
//! `Exited`, `Lost`, and `Failed` are terminal. A restart never revives a session: it
//! creates a new session with a new [`crate::ResourceId`] bound to the same surface.
//! Attach and detach are deliberately **not** events here: presentation never changes a
//! session's state (spec P-03, §4.5 invariant).

/// How a session's child process ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExitStatus {
    /// The process exited by itself with this code.
    Code(i32),
    /// The process was ended by a signal (POSIX) or by job termination (Windows).
    Signaled(i32),
    /// The process ended but its status could not be collected.
    Unknown,
}

/// Lifecycle state of a terminal session (spec §6.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionState {
    /// The daemon is spawning the PTY and child process.
    Creating,
    /// Spawning failed; history (if any) is kept.
    Failed,
    /// The child process is running.
    Running,
    /// Termination was explicitly requested and is escalating (spec §4.5, §6.6).
    Terminating,
    /// The child process ended; history is kept.
    Exited(ExitStatus),
    /// The daemon no longer holds the PTY (after a daemon restart or WSL shutdown).
    Lost,
}

/// Events that move a session between states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionEvent {
    /// The PTY and child process were created.
    Spawned,
    /// Creating the PTY or child process failed.
    SpawnFailed,
    /// An explicit terminate request was accepted (never implied by UI teardown).
    TerminateRequested,
    /// The child process ended with this status.
    ChildExited(ExitStatus),
    /// The daemon lost the PTY.
    PtyLost,
}

/// An event that is not valid in the current state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("session event {event:?} is not valid in state {state:?}")]
pub struct TransitionError {
    /// State the session was in.
    pub state: SessionState,
    /// Event that was rejected.
    pub event: SessionEvent,
}

impl SessionState {
    /// True for states that can never change again (spec §6.2).
    #[must_use]
    pub fn is_terminal(self) -> bool {
        matches!(self, SessionState::Failed | SessionState::Exited(_) | SessionState::Lost)
    }

    /// True while a child process may still be alive.
    #[must_use]
    pub fn is_live(self) -> bool {
        matches!(self, SessionState::Running | SessionState::Terminating)
    }

    /// Applies `event`, returning the next state or an error if the event is not valid here.
    pub fn apply(self, event: SessionEvent) -> Result<SessionState, TransitionError> {
        use SessionEvent as E;
        use SessionState as S;
        let next = match (self, event) {
            (S::Creating, E::Spawned) => S::Running,
            (S::Creating, E::SpawnFailed) => S::Failed,
            (S::Running, E::TerminateRequested) => S::Terminating,
            (S::Running | S::Terminating, E::ChildExited(status)) => S::Exited(status),
            (S::Running | S::Terminating, E::PtyLost) => S::Lost,
            _ => return Err(TransitionError { state: self, event }),
        };
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn any_status() -> impl Strategy<Value = ExitStatus> {
        prop_oneof![
            any::<i32>().prop_map(ExitStatus::Code),
            any::<i32>().prop_map(ExitStatus::Signaled),
            Just(ExitStatus::Unknown),
        ]
    }

    fn any_event() -> impl Strategy<Value = SessionEvent> {
        prop_oneof![
            Just(SessionEvent::Spawned),
            Just(SessionEvent::SpawnFailed),
            Just(SessionEvent::TerminateRequested),
            any_status().prop_map(SessionEvent::ChildExited),
            Just(SessionEvent::PtyLost),
        ]
    }

    #[test]
    fn happy_path_runs_then_exits() {
        let s = SessionState::Creating.apply(SessionEvent::Spawned).unwrap();
        assert_eq!(s, SessionState::Running);
        let s = s.apply(SessionEvent::ChildExited(ExitStatus::Code(0))).unwrap();
        assert_eq!(s, SessionState::Exited(ExitStatus::Code(0)));
        assert!(s.is_terminal());
    }

    #[test]
    fn spawn_failure_is_terminal() {
        let s = SessionState::Creating.apply(SessionEvent::SpawnFailed).unwrap();
        assert_eq!(s, SessionState::Failed);
        assert!(s.is_terminal());
    }

    #[test]
    fn terminate_escalates_through_terminating() {
        let s = SessionState::Running.apply(SessionEvent::TerminateRequested).unwrap();
        assert_eq!(s, SessionState::Terminating);
        assert!(s.is_live());
        let s = s.apply(SessionEvent::ChildExited(ExitStatus::Signaled(9))).unwrap();
        assert_eq!(s, SessionState::Exited(ExitStatus::Signaled(9)));
    }

    #[test]
    fn losing_the_pty_marks_the_session_lost() {
        assert_eq!(SessionState::Running.apply(SessionEvent::PtyLost), Ok(SessionState::Lost));
        assert_eq!(SessionState::Terminating.apply(SessionEvent::PtyLost), Ok(SessionState::Lost));
    }

    #[test]
    fn terminate_twice_is_rejected() {
        let err = SessionState::Terminating.apply(SessionEvent::TerminateRequested).unwrap_err();
        assert_eq!(err.state, SessionState::Terminating);
    }

    #[test]
    fn a_session_cannot_be_terminated_before_it_runs() {
        assert!(SessionState::Creating.apply(SessionEvent::TerminateRequested).is_err());
    }

    proptest! {
        /// Spec §6.2: Exited, Lost, and Failed never change again. A restart is a new session.
        #[test]
        fn terminal_states_reject_every_event(status in any_status(), event in any_event()) {
            for state in [SessionState::Failed, SessionState::Exited(status), SessionState::Lost] {
                prop_assert!(state.apply(event).is_err());
            }
        }

        /// Whatever happens, a session never returns to `Creating`, and once it has left
        /// the live states it never becomes live again.
        #[test]
        fn sessions_never_come_back_to_life(events in proptest::collection::vec(any_event(), 0..32)) {
            let mut state = SessionState::Creating;
            let mut was_terminal = false;
            for event in events {
                if let Ok(next) = state.apply(event) {
                    prop_assert_ne!(next, SessionState::Creating);
                    prop_assert!(!was_terminal, "left a terminal state: {:?} -> {:?}", state, next);
                    state = next;
                }
                was_terminal |= state.is_terminal();
            }
        }
    }
}

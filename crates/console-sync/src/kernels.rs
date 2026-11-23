//! Kernel session status for the clients that subscribed to it (spec §3.1 kernel manager, §6.6,
//! §7.3 "Subscriptions: kernel session status").
//!
//! A subscriber receives every kernel session the daemon holds, one per message, then one
//! message for each change, in the order the changes happened (client.md). A change of a
//! session whose earlier change the subscriber has not received yet takes that change's place
//! with the latest state: a subscriber that falls behind may get only the latest state of a
//! session, but never one session's change before another session's earlier one (the old
//! session's end always comes before its restart's start). What is held per subscriber is the
//! queue of the sessions it has still to receive, one entry per session, and the latest record
//! is kept only while a subscriber still has to receive it.
//!
//! **The last input** (spec §4.6 "a pane shows an indicator when another client typed into the
//! session in the last 10 s", client.md "Typing indicator"): each status carries when the
//! daemon last accepted typing (a key pressed, text, a paste; as for the size authority of spec
//! §7.6) for the session and whether the subscriber sent it. Input is
//! reported to the subscribers only when the client that typed changed or its last report is
//! [`INPUT_REPORT_INTERVAL`] old, so steady typing never floods them. One record per kernel
//! session, dropped with the session's final status.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use console_domain::ids::KernelSessionId;
use console_domain::kernel::KernelSessionInfo;
use console_protocol::client::{INPUT_REPORT_INTERVAL, pb};
use console_protocol::common::pb as common_pb;

use crate::SyncError;

/// The last input the daemon accepted for one kernel session.
#[derive(Debug, Clone, Copy)]
struct LastInput<C> {
    /// The client that sent it.
    client: C,
    /// When it was accepted (the daemon's clock, milliseconds since the Unix epoch).
    at_ms: u64,
    /// When input of the session was last reported to the subscribers.
    reported_ms: u64,
}

/// The kernel session publisher. See the module documentation.
#[derive(Debug)]
pub(crate) struct KernelSessions<C> {
    /// The latest record of each kernel session a subscriber has still to receive.
    latest: BTreeMap<KernelSessionId, common_pb::KernelSessionInfo>,
    /// Per subscriber, the kernel sessions it has still to receive, in the order of their
    /// first change it has not received; each at most once.
    pending: BTreeMap<C, VecDeque<KernelSessionId>>,
    /// The last input of each kernel session that is not final.
    inputs: BTreeMap<KernelSessionId, LastInput<C>>,
}

impl<C> Default for KernelSessions<C> {
    fn default() -> Self {
        Self { latest: BTreeMap::new(), pending: BTreeMap::new(), inputs: BTreeMap::new() }
    }
}

impl<C: Copy + Ord> KernelSessions<C> {
    /// Subscribes `client` (again); it will receive every session of `sessions`.
    pub(crate) fn subscribe<'a>(
        &mut self,
        client: C,
        sessions: impl IntoIterator<Item = &'a KernelSessionInfo>,
    ) -> Result<(), SyncError> {
        let mut ids = VecDeque::new();
        for info in sessions {
            self.latest.insert(info.id, common_pb::KernelSessionInfo::try_from(info)?);
            if !ids.contains(&info.id) {
                ids.push_back(info.id);
            }
        }
        self.pending.insert(client, ids);
        self.collect();
        Ok(())
    }

    /// Ends the subscription of `client`; false when it had none.
    pub(crate) fn unsubscribe(&mut self, client: C) -> bool {
        let removed = self.pending.remove(&client).is_some();
        self.collect();
        removed
    }

    /// A kernel session was added or changed. Returns the subscribers.
    pub(crate) fn changed(&mut self, info: &KernelSessionInfo) -> Result<Vec<C>, SyncError> {
        self.changed_for(info, |_| true)
    }

    /// Kernel session `info` is to be sent again, to the subscribers that `wanted` only (the
    /// others may still get it, when they have a change of it pending anyway). Returns those it
    /// was queued for.
    pub(crate) fn changed_for(
        &mut self,
        info: &KernelSessionInfo,
        wanted: impl Fn(&C) -> bool,
    ) -> Result<Vec<C>, SyncError> {
        if info.state.is_final() {
            self.inputs.remove(&info.id);
        }
        if self.pending.is_empty() {
            return Ok(Vec::new());
        }
        self.latest.insert(info.id, common_pb::KernelSessionInfo::try_from(info)?);
        let mut told = Vec::new();
        for (client, ids) in &mut self.pending {
            if wanted(client) {
                if !ids.contains(&info.id) {
                    ids.push_back(info.id);
                }
                told.push(*client);
            }
        }
        self.collect();
        Ok(told)
    }

    /// `client` typed into the live kernel session `kernel` at `at_ms` (milliseconds since the
    /// Unix epoch). Whether to tell the subscribers now ([`Self::changed`] with the session's
    /// status): the client that typed changed, or input was last reported
    /// [`INPUT_REPORT_INTERVAL`] or longer ago.
    pub(crate) fn input(&mut self, kernel: KernelSessionId, client: C, at_ms: u64) -> bool {
        let interval = u64::try_from(INPUT_REPORT_INTERVAL.as_millis()).unwrap_or(u64::MAX);
        let last = self.inputs.get(&kernel).copied();
        let report = last.is_none_or(|last| {
            last.client != client || at_ms.saturating_sub(last.reported_ms) >= interval
        });
        let reported_ms = match last {
            Some(last) if !report => last.reported_ms,
            _ => at_ms,
        };
        self.inputs.insert(kernel, LastInput { client, at_ms, reported_ms });
        report
    }

    /// The next status message for `client`, if any: the session's latest record, with its last
    /// input as this client is told it.
    pub(crate) fn pull(&mut self, client: C) -> Option<pb::server_message::Body> {
        let id = self.pending.get_mut(&client)?.pop_front()?;
        let info = self.latest.get(&id).cloned();
        if !self.pending.values().any(|ids| ids.contains(&id)) {
            self.latest.remove(&id);
        }
        let input = self.inputs.get(&id);
        let (last_input_at_ms, last_input_here) =
            (input.map(|input| input.at_ms), input.is_some_and(|input| input.client == client));
        info.map(|info| {
            pb::server_message::Body::KernelSessionChanged(pb::KernelSessionChanged {
                kernel_session: Some(info),
                last_input_at_ms,
                last_input_here,
            })
        })
    }

    /// Drops the records no subscriber has still to receive.
    fn collect(&mut self) {
        let wanted: BTreeSet<KernelSessionId> = self.pending.values().flatten().copied().collect();
        self.latest.retain(|id, _| wanted.contains(id));
    }

    /// Records held (for tests and diagnostics).
    #[cfg(test)]
    pub(crate) fn held(&self) -> usize {
        self.latest.len()
    }
}

#[cfg(test)]
mod tests {
    use console_domain::env::{EnvPath, ExecEnv};
    use console_domain::ids::{RunId, SurfaceId};
    use console_domain::kernel::KernelExit;
    use console_domain::kernel::{KernelLevel, KernelState, LaunchSpec, TerminalSize};

    use super::*;

    fn info(state: KernelState) -> KernelSessionInfo {
        let launch = LaunchSpec {
            env: ExecEnv::Wsl { distro: "Ubuntu".into() },
            program: "bash".into(),
            args: Vec::new(),
            cwd: None,
            env_overrides: Vec::new(),
            level: KernelLevel::Full,
        };
        KernelSessionInfo {
            id: KernelSessionId::new(),
            surface: SurfaceId::new(),
            launch,
            level: KernelLevel::Full,
            state,
            size: TerminalSize::new(80, 24).unwrap(),
            cwd: Some(EnvPath::Wsl { distro: "Ubuntu".into(), path: "/home/u".into() }),
            fallback_run: Some(RunId::new()),
            wsl: None,
        }
    }

    fn ended() -> KernelState {
        KernelState::Ended(KernelExit::Code(0))
    }

    fn ids(sessions: &mut KernelSessions<u32>, client: u32) -> Vec<Vec<u8>> {
        std::iter::from_fn(|| sessions.pull(client))
            .map(|body| match body {
                pb::server_message::Body::KernelSessionChanged(changed) => {
                    changed.kernel_session.unwrap().id
                }
                other => panic!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn a_subscriber_gets_every_session_then_the_latest_of_each_change() {
        let mut sessions = KernelSessions::default();
        let a = info(KernelState::Starting);
        let b = info(KernelState::Idle);
        sessions.subscribe(1, [&a, &b]).unwrap();
        assert_eq!(ids(&mut sessions, 1).len(), 2);
        assert_eq!(sessions.held(), 0, "nothing is held once delivered");

        let mut a2 = a.clone();
        a2.state = KernelState::Idle;
        let mut a3 = a.clone();
        a3.state = ended();
        assert_eq!(sessions.changed(&a2).unwrap(), [1]);
        assert_eq!(sessions.changed(&a3).unwrap(), [1]);
        let body = sessions.pull(1).unwrap();
        let pb::server_message::Body::KernelSessionChanged(changed) = body else { panic!() };
        let latest = KernelSessionInfo::try_from(changed.kernel_session.unwrap()).unwrap();
        assert_eq!(latest, a3, "only the latest state");
        assert!(sessions.pull(1).is_none());
    }

    #[test]
    fn changes_arrive_in_the_order_they_happened() {
        let mut sessions = KernelSessions::default();
        let old = info(KernelState::Idle);
        sessions.subscribe(1, [&old]).unwrap();
        assert_eq!(ids(&mut sessions, 1).len(), 1);
        // A restart: the old session ends, then its successor starts and changes again before
        // the subscriber reads anything.
        let ended = KernelSessionInfo { state: ended(), ..old.clone() };
        let new = info(KernelState::Starting);
        let new_idle = KernelSessionInfo { state: KernelState::Idle, ..new.clone() };
        sessions.changed(&ended).unwrap();
        sessions.changed(&new).unwrap();
        sessions.changed(&new_idle).unwrap();
        let received: Vec<KernelSessionInfo> = std::iter::from_fn(|| sessions.pull(1))
            .map(|body| match body {
                pb::server_message::Body::KernelSessionChanged(changed) => {
                    KernelSessionInfo::try_from(changed.kernel_session.unwrap()).unwrap()
                }
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(received, [ended, new_idle], "the old end first; the new one coalesced");
    }

    /// The last input as each subscriber is told it: when, and whether it sent it.
    fn last_input(sessions: &mut KernelSessions<u32>, client: u32) -> Option<(Option<u64>, bool)> {
        match sessions.pull(client)? {
            pb::server_message::Body::KernelSessionChanged(changed) => {
                Some((changed.last_input_at_ms, changed.last_input_here))
            }
            other => panic!("{other:?}"),
        }
    }

    /// Spec §4.6, client.md "Typing indicator": every subscriber learns who typed last, each
    /// with `here` for itself; steady typing of one client is reported every 2 s only, a change
    /// of the client at once.
    #[test]
    fn input_is_reported_to_every_subscriber_when_the_typist_changes_or_every_two_seconds() {
        let mut sessions = KernelSessions::default();
        let live = info(KernelState::Idle);
        sessions.subscribe(1, [&live]).unwrap();
        sessions.subscribe(2, [&live]).unwrap();
        assert_eq!(last_input(&mut sessions, 1), Some((None, false)), "no input yet");
        assert_eq!(last_input(&mut sessions, 2), Some((None, false)));

        // Client 1 types: both are told, each with `here` for itself.
        let typed = |sessions: &mut KernelSessions<u32>, client: u32, at: u64| {
            if sessions.input(live.id, client, at) {
                sessions.changed(&live).unwrap()
            } else {
                Vec::new()
            }
        };
        assert_eq!(typed(&mut sessions, 1, 10_000), [1, 2]);
        assert_eq!(last_input(&mut sessions, 1), Some((Some(10_000), true)));
        assert_eq!(last_input(&mut sessions, 2), Some((Some(10_000), false)));
        // Steady typing of the same client: not again within 2 s.
        assert!(typed(&mut sessions, 1, 10_500).is_empty());
        assert!(typed(&mut sessions, 1, 11_999).is_empty());
        assert!(sessions.pull(2).is_none());
        // 2 s after the last report: told again, with the latest time.
        assert_eq!(typed(&mut sessions, 1, 12_000), [1, 2]);
        assert_eq!(last_input(&mut sessions, 2), Some((Some(12_000), false)));
        // Another client types: at once.
        assert_eq!(typed(&mut sessions, 2, 12_100), [1, 2]);
        assert_eq!(last_input(&mut sessions, 1), Some((Some(12_100), false)));
        assert_eq!(last_input(&mut sessions, 2), Some((Some(12_100), true)));
        // A late subscriber learns it with the session.
        sessions.subscribe(3, [&live]).unwrap();
        assert_eq!(last_input(&mut sessions, 3), Some((Some(12_100), false)));
        // An unchanged status for the last input goes to those that read it only (2.3).
        assert!(sessions.input(live.id, 1, 12_200));
        assert_eq!(sessions.changed_for(&live, |client| *client != 3).unwrap(), [1, 2]);
        assert!(sessions.pull(3).is_none(), "not to a client of 2.2");
        assert_eq!(last_input(&mut sessions, 2), Some((Some(12_200), false)));
        assert_eq!(last_input(&mut sessions, 1), Some((Some(12_200), true)));
        assert_eq!(sessions.held(), 0, "nothing is held for nobody");

        // The session ends: its last input goes with it.
        let ended = KernelSessionInfo { state: ended(), ..live.clone() };
        sessions.changed(&ended).unwrap();
        assert_eq!(last_input(&mut sessions, 1), Some((None, false)));
        assert!(sessions.inputs.is_empty(), "nothing is held for an ended session");
    }

    #[test]
    fn without_subscribers_nothing_is_held() {
        let mut sessions = KernelSessions::<u32>::default();
        assert!(sessions.changed(&info(KernelState::Idle)).unwrap().is_empty());
        assert_eq!(sessions.held(), 0);
        sessions.subscribe(1, [&info(KernelState::Idle)]).unwrap();
        assert_eq!(sessions.held(), 1);
        assert!(sessions.unsubscribe(1));
        assert_eq!(sessions.held(), 0);
        assert!(sessions.pull(1).is_none());
    }
}

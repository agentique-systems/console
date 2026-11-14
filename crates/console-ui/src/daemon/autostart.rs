//! How often a window may start the daemon (spec §6.7 "Start and discovery", §2.4 M-07).
//!
//! "The GUI or CLI starts it on demand when the socket is absent." A daemon that is absent
//! because it cannot run (a broken install, a full disk, a crash at start) would be started
//! again on every reconnection attempt, for as long as the window is open. So starts are
//! rationed. The ration is about *starting*: connecting to a daemon that is there is tried on
//! every step of the backoff schedule regardless, so a daemon that somebody else starts is
//! found at once.
//!
//! The rule, in [`AutostartBudget::allow`]:
//!
//! * at most [`MAX_STARTS`] starts in any [`START_WINDOW`];
//! * while the last start has not led to a connection, no further start for [`START_GRACE`]:
//!   that daemon may still be on its way up.
//!
//! This module is pure: the caller passes the time.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Starts of the daemon a window may make in any [`START_WINDOW`] *(tunable)*.
pub const MAX_STARTS: usize = 3;

/// The time over which starts are counted *(tunable)*. After [`MAX_STARTS`] failed starts a
/// window only connects, and starts a daemon again when the oldest start is this long ago.
pub const START_WINDOW: Duration = Duration::from_secs(300);

/// How long a started daemon is given to answer before another one may be started
/// *(tunable)*. It is the interval at which `console-client` itself starts another daemon
/// inside one connect call, for the case that the first one met an exiting daemon that still
/// held the instance lock.
pub const START_GRACE: Duration = Duration::from_secs(3);

/// How long one connect call that starts the daemon waits for it *(tunable)*. Shorter than
/// [`START_GRACE`] on purpose: `console-client` starts a second daemon when a connect call
/// lasts that long, and this window wants every start to pass through its budget.
pub const START_WAIT: Duration = Duration::from_millis(2500);

/// Rations the starts of the daemon by one window; see the module documentation.
#[derive(Debug, Default)]
pub(crate) struct AutostartBudget {
    /// When the daemon was started, oldest first; never more than [`MAX_STARTS`] entries.
    starts: VecDeque<Instant>,
    /// When the last start was made, while no connection has followed it.
    unanswered_since: Option<Instant>,
    /// Why the last start led to no connection, if it said so.
    last_error: Option<String>,
}

impl AutostartBudget {
    /// Whether the daemon may be started at `now`. If not, the text says why and when the
    /// next start is possible; the window shows it.
    pub(crate) fn allow(&mut self, now: Instant) -> Result<(), String> {
        while self.starts.front().is_some_and(|start| now.duration_since(*start) >= START_WINDOW) {
            self.starts.pop_front();
        }
        let reason = |text: String| match &self.last_error {
            Some(error) => format!("{text} (last start: {error})"),
            None => text,
        };
        if let Some(oldest) = self.starts.front().filter(|_| self.starts.len() >= MAX_STARTS) {
            let wait = START_WINDOW.saturating_sub(now.duration_since(*oldest));
            return Err(reason(format!(
                "starting the daemon was tried {MAX_STARTS} times; it is tried again in about \
                 {} s",
                wait.as_secs().max(1)
            )));
        }
        if let Some(since) = self.unanswered_since {
            let waited = now.duration_since(since);
            if waited < START_GRACE {
                return Err(reason(format!(
                    "a daemon was started {} ms ago and has not answered yet",
                    waited.as_millis()
                )));
            }
        }
        Ok(())
    }

    /// Records that the daemon was started at `now`. `error` is why the same connect call
    /// then failed, if it did.
    pub(crate) fn started(&mut self, now: Instant, error: Option<String>) {
        if self.starts.len() >= MAX_STARTS {
            // Only reached when a caller starts without asking `allow`; keep the bound anyway.
            self.starts.pop_front();
        }
        self.starts.push_back(now);
        self.unanswered_since = error.is_some().then_some(now);
        self.last_error = error;
    }

    /// Records a completed connection: the daemon is there, whoever started it. The count of
    /// starts stays, so a daemon that comes up and dies at once is not restarted for ever.
    pub(crate) fn connected(&mut self) {
        self.unanswered_since = None;
        self.last_error = None;
    }

    /// How many starts count against the budget right now.
    #[cfg(test)]
    pub(crate) fn counted(&self) -> usize {
        self.starts.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAILED: &str = "the daemon was not reachable within 2.5s";

    fn failed() -> Option<String> {
        Some(FAILED.to_owned())
    }

    #[test]
    fn a_new_window_may_start_the_daemon() {
        let mut budget = AutostartBudget::default();
        assert_eq!(budget.allow(Instant::now()), Ok(()));
    }

    #[test]
    fn an_unanswered_start_is_given_time_before_the_next_one() {
        let t0 = Instant::now();
        let mut budget = AutostartBudget::default();
        budget.started(t0, failed());

        let soon = budget.allow(t0 + Duration::from_millis(400)).unwrap_err();
        assert_eq!(
            soon,
            format!(
                "a daemon was started 400 ms ago and has not answered yet (last start: {FAILED})"
            )
        );
        assert!(budget.allow(t0 + START_GRACE - Duration::from_millis(1)).is_err());
        assert_eq!(budget.allow(t0 + START_GRACE), Ok(()));
    }

    #[test]
    fn a_start_that_led_to_a_connection_does_not_delay_the_next_one() {
        let t0 = Instant::now();
        let mut budget = AutostartBudget::default();
        // The connect call that started the daemon succeeded.
        budget.started(t0, None);
        budget.connected();
        // The daemon is stopped a moment later (by the user, or by an update): start again.
        assert_eq!(budget.allow(t0 + Duration::from_millis(50)), Ok(()));
    }

    #[test]
    fn a_daemon_that_never_comes_up_is_started_a_bounded_number_of_times() {
        let t0 = Instant::now();
        let mut budget = AutostartBudget::default();
        // The window asks on every step of the backoff schedule for an hour.
        let mut starts = Vec::new();
        let mut refusals = 0u32;
        let mut now = t0;
        while now.duration_since(t0) < Duration::from_secs(3600) {
            match budget.allow(now) {
                Ok(()) => {
                    starts.push(now.duration_since(t0));
                    budget.started(now, failed());
                }
                Err(_) => refusals += 1,
            }
            now += Duration::from_secs(5);
        }
        // Three at the start, then three per window: 36 in the hour instead of 720.
        assert_eq!(starts.len(), MAX_STARTS * 12, "{starts:?}");
        assert!(refusals > 600);
        for window in starts.windows(MAX_STARTS + 1) {
            let span = window[MAX_STARTS] - window[0];
            assert!(span >= START_WINDOW, "{} starts within {span:?}", MAX_STARTS + 1);
        }
        assert!(budget.counted() <= MAX_STARTS);
    }

    #[test]
    fn an_exhausted_budget_says_when_it_tries_again() {
        let t0 = Instant::now();
        let mut budget = AutostartBudget::default();
        for n in 0..MAX_STARTS as u32 {
            let at = t0 + START_GRACE * n;
            assert_eq!(budget.allow(at), Ok(()));
            budget.started(at, failed());
        }
        let later = t0 + Duration::from_secs(100);
        assert_eq!(
            budget.allow(later).unwrap_err(),
            format!(
                "starting the daemon was tried 3 times; it is tried again in about 200 s \
                 (last start: {FAILED})"
            )
        );
        // When the oldest start has left the window, one more is allowed.
        assert_eq!(budget.allow(t0 + START_WINDOW), Ok(()));
    }

    #[test]
    fn a_daemon_that_starts_and_dies_at_once_is_not_restarted_for_ever() {
        let t0 = Instant::now();
        let mut budget = AutostartBudget::default();
        let mut started = 0;
        // Every start works, and the connection is lost a moment later, every 10 s.
        for step in 0..60u32 {
            let now = t0 + Duration::from_secs(10) * step;
            if budget.allow(now).is_ok() {
                budget.started(now, None);
                budget.connected();
                started += 1;
            }
        }
        // Ten minutes: two windows, three starts each.
        assert_eq!(started, 2 * MAX_STARTS);
    }

    // One connect call that starts the daemon ends before a second start would be due.
    const _: () = assert!(START_WAIT.as_millis() < START_GRACE.as_millis());
}

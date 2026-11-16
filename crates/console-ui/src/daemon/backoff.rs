//! When to try the daemon again (spec §6.8, §1.5 M-07 and M-09).
//!
//! Two goals pull in opposite directions. A window that lost its daemon should be back as soon
//! as the daemon is (M-07: reconnect p95 < 300 ms), so the first retry is immediate. A window
//! whose daemon stays away must not spin (M-09: an idle GUI uses less than 1 % of one core), so
//! the wait doubles up to a cap, and while it waits nothing else wakes the process.

use std::time::Duration;

/// The wait before the second retry; every later one doubles it, up to [`RECONNECT_DELAY_CAP`].
pub const RECONNECT_DELAY_STEP: Duration = Duration::from_millis(100);

/// The longest wait between two attempts *(tunable)*: a window without a daemon wakes up once
/// in this time, and a daemon that comes back is found at most this much later.
pub const RECONNECT_DELAY_CAP: Duration = Duration::from_secs(5);

/// The wait between two attempts while the daemon speaks no protocol version this window
/// speaks *(tunable)*. Trying again cannot help until one of the two programs is replaced, so
/// the worker only looks now and then.
pub const INCOMPATIBLE_RETRY_DELAY: Duration = Duration::from_secs(30);

/// How long a connection must have lasted to count as working *(tunable)*. When such a
/// connection is lost, the count of failed attempts starts again and the first retry is
/// immediate; a connection that ends sooner continues the schedule, so a daemon that accepts
/// and drops its clients at once is not retried in a tight loop.
pub const STABLE_CONNECTION: Duration = Duration::from_secs(2);

/// How long to wait before connection attempt number `attempt`, where 0 is the first connection
/// of a window and `n` is the n-th attempt after a failure or a loss.
///
/// | attempt | 0 | 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 and later |
/// |---|---|---|---|---|---|---|---|---|---|
/// | wait | 0 | 0 | 100 ms | 200 ms | 400 ms | 800 ms | 1.6 s | 3.2 s | 5 s |
///
/// The schedule is fixed: the first retry is immediate, the wait never shrinks as `attempt`
/// grows, and it never exceeds [`RECONNECT_DELAY_CAP`]. There is no jitter in it. One window
/// talks to one local daemon, so there is no crowd to spread out; a caller that has one adds
/// its own.
#[must_use]
pub fn reconnect_delay(attempt: u32) -> Duration {
    match attempt {
        0 | 1 => Duration::ZERO,
        _ => {
            // 2^(attempt - 2) steps; past 2^16 the product is far above the cap anyway.
            let doublings = (attempt - 2).min(16);
            RECONNECT_DELAY_STEP.saturating_mul(1u32 << doublings).min(RECONNECT_DELAY_CAP)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_connection_and_the_first_retry_are_immediate() {
        assert_eq!(reconnect_delay(0), Duration::ZERO);
        assert_eq!(reconnect_delay(1), Duration::ZERO);
        assert!(reconnect_delay(2) > Duration::ZERO, "the second retry waits");
    }

    #[test]
    fn the_wait_doubles_up_to_the_cap() {
        let waits: Vec<u64> =
            (0..=9).map(|attempt| reconnect_delay(attempt).as_millis() as u64).collect();
        assert_eq!(waits, [0, 0, 100, 200, 400, 800, 1600, 3200, 5000, 5000]);
    }

    #[test]
    fn the_wait_is_bounded_and_never_shrinks() {
        let mut previous = Duration::ZERO;
        for attempt in (0..2_000).chain([u32::MAX - 1, u32::MAX]) {
            let wait = reconnect_delay(attempt);
            assert!(wait <= RECONNECT_DELAY_CAP, "attempt {attempt}: {wait:?}");
            assert!(wait >= previous, "attempt {attempt}: {wait:?} after {previous:?}");
            previous = wait;
        }
        assert_eq!(reconnect_delay(u32::MAX), RECONNECT_DELAY_CAP);
    }

    /// Spec §1.5 M-09: a window whose daemon stays away wakes up rarely. Over ten minutes the
    /// schedule makes at most one attempt per cap interval, plus the quick ones at the start.
    #[test]
    fn a_missing_daemon_costs_few_wakeups() {
        let mut elapsed = Duration::ZERO;
        let mut attempts = 0u32;
        while elapsed <= Duration::from_secs(600) {
            elapsed += reconnect_delay(attempts);
            attempts += 1;
        }
        assert!(attempts <= 600 / 5 + 10, "{attempts} attempts in ten minutes");
    }

    // An incompatible daemon is looked at less often than a missing one, and a connection
    // counts as working only after it has outlived the first waits of the schedule.
    const _: () = assert!(INCOMPATIBLE_RETRY_DELAY.as_millis() > RECONNECT_DELAY_CAP.as_millis());
    const _: () = assert!(STABLE_CONNECTION.as_millis() > RECONNECT_DELAY_STEP.as_millis());
}

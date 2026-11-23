//! Timing counters of the session host's data path, for M-08's host stage
//! (`benchmarks/tests/flood.rs`, spec §1.5): how large the pseudoterminal's reads are and how long
//! the reader waits for the loop, where the loop's time goes (feeding the engine, its actions and
//! timers, handing frames to the connection's writer, waiting, and for what), and how large the
//! frames are and how long their writes take. The host logs them once, when it exits (target
//! `console_host::profile`).
//!
//! Only with the feature `profile`, which no shipped build has: without it nothing is counted,
//! no clock is read, and every call does nothing.

/// What is counted. A `…Ns` counter adds nanoseconds; the others add counts or bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Counter {
    /// Reads of the pseudoterminal that returned bytes.
    Reads,
    /// The bytes they returned.
    ReadBytes,
    /// Reads that filled the reader's whole buffer.
    FullReads,
    /// Time in those reads (waiting for the program and the pseudoterminal).
    ReadNs,
    /// Time the reader took to append what it read to the loop's queue, waiting while it was full.
    HandNs,
    /// Appends that waited for room in the loop's queue (the loop was behind).
    QueueFull,
    /// The longest work of one turn of the loop, from what woke it to its next wait (handling
    /// the branch, then the feed, actions, timers, and queueing): how long anything that arrives
    /// waits for the loop at most. A maximum, not a sum; it includes the kernel's start.
    TurnMaxNs,
    /// The longest of the turns that handed the engine output (at most `FEED_BYTES`).
    FeedTurnMaxNs,
    /// Turns of the loop.
    Turns,
    /// Time feeding the engine the pseudoterminal's bytes (scanner, emulator, logical lines,
    /// encoding).
    FeedNs,
    /// Time in the engine's actions and timers.
    ActNs,
    /// Time handing frames to the connection's writer.
    QueueNs,
    /// Time in what woke the loop (taking a chunk, a daemon message, …).
    BranchNs,
    /// Turns woken by output in the queue from the pseudoterminal.
    WakeChunk,
    /// The time those turns waited.
    WaitChunkNs,
    /// Turns woken by a message of the daemon (credit, acknowledgement, …).
    WakeDaemon,
    /// The time those turns waited.
    WaitDaemonNs,
    /// Turns woken by room in the writer's queue.
    WakeRoom,
    /// The time those turns waited.
    WaitRoomNs,
    /// Turns woken by anything else (timers, kernel events, connections).
    WakeOther,
    /// The time those turns waited.
    WaitOtherNs,
    /// Frames the writer wrote.
    Frames,
    /// Their bytes.
    FrameBytes,
    /// The time their writes took, waiting for the pipe included.
    WriteNs,
}

#[cfg(feature = "profile")]
mod counting {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Instant;

    use super::Counter;

    const COUNTERS: usize = Counter::WriteNs as usize + 1;

    static VALUES: [AtomicU64; COUNTERS] = [const { AtomicU64::new(0) }; COUNTERS];

    /// When the first and the last read with bytes ended, in nanoseconds after [`origin`].
    static FIRST_READ: AtomicU64 = AtomicU64::new(u64::MAX);
    static LAST_READ: AtomicU64 = AtomicU64::new(0);

    fn origin() -> Instant {
        static ORIGIN: OnceLock<Instant> = OnceLock::new();
        *ORIGIN.get_or_init(Instant::now)
    }

    fn nanos(since: Instant) -> u64 {
        u64::try_from(since.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    pub(crate) fn add(counter: Counter, value: u64) {
        VALUES[counter as usize].fetch_add(value, Ordering::Relaxed);
    }

    pub(crate) fn max(counter: Counter, value: u64) {
        VALUES[counter as usize].fetch_max(value, Ordering::Relaxed);
    }

    pub(crate) fn read_ended() {
        let at = nanos(origin());
        FIRST_READ.fetch_min(at, Ordering::Relaxed);
        LAST_READ.fetch_max(at, Ordering::Relaxed);
    }

    /// A stopwatch whose laps go to counters.
    pub(crate) struct Timer(Instant);

    impl Timer {
        pub(crate) fn start() -> Timer {
            let _ = origin();
            Timer(Instant::now())
        }

        /// Adds the time since the start or the last lap to `counter`, and returns it (ns).
        pub(crate) fn lap(&mut self, counter: Counter) -> u64 {
            let now = Instant::now();
            let lap = u64::try_from((now - self.0).as_nanos()).unwrap_or(u64::MAX);
            add(counter, lap);
            self.0 = now;
            lap
        }
    }

    pub(crate) fn report() -> String {
        let get = |counter: Counter| VALUES[counter as usize].load(Ordering::Relaxed);
        let ms = |counter: Counter| get(counter) as f64 / 1e6;
        let mean_kib =
            |bytes: Counter, count: Counter| get(bytes) as f64 / 1024.0 / get(count).max(1) as f64;
        let (first, last) = (FIRST_READ.load(Ordering::Relaxed), LAST_READ.load(Ordering::Relaxed));
        let span = if last > first { (last - first) as f64 / 1e6 } else { 0.0 };
        format!(
            "span {span:.1} ms from the first read to the last; reader: {} reads, {:.1} MB, mean \
             {:.1} KiB, {} full, reading {:.1} ms, handing over {:.1} ms ({} waits for room); \
             loop: {} turns, feeding {:.1} ms, actions and timers {:.1} ms, queueing frames {:.1} \
             ms, woken {:.1} ms, longest turn {:.2} ms, longest feeding turn {:.2} ms; \
             waited for chunks {} times {:.1} ms, for the daemon {} times {:.1} ms, for the \
             writer's room {} times {:.1} ms, for other things {} times {:.1} ms; writer: {} \
             frames, {:.1} MB, mean {:.1} KiB, writing {:.1} ms",
            get(Counter::Reads),
            get(Counter::ReadBytes) as f64 / 1e6,
            mean_kib(Counter::ReadBytes, Counter::Reads),
            get(Counter::FullReads),
            ms(Counter::ReadNs),
            ms(Counter::HandNs),
            get(Counter::QueueFull),
            get(Counter::Turns),
            ms(Counter::FeedNs),
            ms(Counter::ActNs),
            ms(Counter::QueueNs),
            ms(Counter::BranchNs),
            ms(Counter::TurnMaxNs),
            ms(Counter::FeedTurnMaxNs),
            get(Counter::WakeChunk),
            ms(Counter::WaitChunkNs),
            get(Counter::WakeDaemon),
            ms(Counter::WaitDaemonNs),
            get(Counter::WakeRoom),
            ms(Counter::WaitRoomNs),
            get(Counter::WakeOther),
            ms(Counter::WaitOtherNs),
            get(Counter::Frames),
            get(Counter::FrameBytes) as f64 / 1e6,
            mean_kib(Counter::FrameBytes, Counter::Frames),
            ms(Counter::WriteNs),
        )
    }
}

#[cfg(not(feature = "profile"))]
mod counting {
    use super::Counter;

    pub(crate) fn add(_counter: Counter, _value: u64) {}

    pub(crate) fn max(_counter: Counter, _value: u64) {}

    pub(crate) fn read_ended() {}

    /// Counts nothing without the feature `profile`.
    pub(crate) struct Timer;

    impl Timer {
        pub(crate) fn start() -> Timer {
            Timer
        }

        pub(crate) fn lap(&mut self, _counter: Counter) -> u64 {
            0
        }
    }
}

pub(crate) use counting::{Timer, add, max, read_ended};

/// Logs the counters (feature `profile` only).
pub(crate) fn log() {
    #[cfg(feature = "profile")]
    tracing::info!(target: "console_host::profile", "{}", counting::report());
}

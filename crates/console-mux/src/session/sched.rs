//! The fairness scheduler shared by all sessions of a daemon (spec §6.4: "sessions are
//! scheduled fairly, round-robin per parse quantum, so one noisy session cannot starve the
//! rest").
//!
//! A session's worker takes a [`Turn`] before it parses, parses at most one quantum, and gives
//! the turn back. Turns are granted strictly in the order they were asked for, and a worker
//! that wants another one joins the end of the queue: that is round-robin over the sessions
//! that have output to parse. A session without output never asks, so it costs nothing.
//!
//! # The bound
//!
//! With `permits` turns running at once, a session that asks while `ahead` sessions are
//! queued before it starts parsing after at most `⌈(ahead + 1) / permits⌉` turns of other
//! sessions have ended. `ahead` is at most the number of other sessions with unparsed output,
//! because each session holds or waits for at most one turn.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

/// Round-robin turns for parsing; see the module documentation.
#[derive(Debug)]
pub(crate) struct Scheduler {
    state: Mutex<State>,
}

#[derive(Debug)]
struct State {
    /// Turns that nobody holds.
    free: usize,
    /// Workers waiting for a turn, first come first.
    queue: VecDeque<Arc<Waiter>>,
    /// Turns granted so far.
    granted: u64,
}

#[derive(Debug, Default)]
struct Waiter {
    granted: Mutex<bool>,
    wake: Condvar,
}

/// A granted turn. Dropping it passes the turn to the worker that has waited longest.
#[derive(Debug)]
pub(crate) struct Turn<'a> {
    scheduler: &'a Scheduler,
}

impl Scheduler {
    /// A scheduler that lets `permits` sessions parse at the same time (at least one).
    pub(crate) fn new(permits: usize) -> Scheduler {
        Scheduler {
            state: Mutex::new(State { free: permits.max(1), queue: VecDeque::new(), granted: 0 }),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // A panic while holding the lock cannot leave the counters inconsistent: every
        // critical section below is a few assignments.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Blocks until it is this caller's turn.
    pub(crate) fn acquire(&self) -> Turn<'_> {
        let waiter = {
            let mut state = self.state();
            if state.free > 0 && state.queue.is_empty() {
                state.free -= 1;
                state.granted += 1;
                return Turn { scheduler: self };
            }
            let waiter = Arc::new(Waiter::default());
            state.queue.push_back(Arc::clone(&waiter));
            waiter
        };
        let mut granted = waiter.granted.lock().unwrap_or_else(PoisonError::into_inner);
        while !*granted {
            granted = waiter.wake.wait(granted).unwrap_or_else(PoisonError::into_inner);
        }
        Turn { scheduler: self }
    }

    /// Number of workers waiting for a turn right now.
    pub(crate) fn waiting(&self) -> usize {
        self.state().queue.len()
    }

    /// Number of turns granted so far.
    pub(crate) fn granted(&self) -> u64 {
        self.state().granted
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let next = {
            let mut state = self.scheduler.state();
            match state.queue.pop_front() {
                // The turn goes straight to the next worker; `free` does not change.
                Some(next) => {
                    state.granted += 1;
                    Some(next)
                }
                None => {
                    state.free += 1;
                    None
                }
            }
        };
        if let Some(next) = next {
            *next.granted.lock().unwrap_or_else(PoisonError::into_inner) = true;
            next.wake.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    /// Starts a thread that asks for a turn, reports `name` when it has it, and gives the
    /// turn back when told to.
    fn contender(
        scheduler: &Arc<Scheduler>,
        name: usize,
        order: &mpsc::Sender<usize>,
    ) -> (mpsc::Sender<()>, std::thread::JoinHandle<()>) {
        let (release, released) = mpsc::channel::<()>();
        let (scheduler, order) = (Arc::clone(scheduler), order.clone());
        let thread = std::thread::spawn(move || {
            let turn = scheduler.acquire();
            order.send(name).expect("the test listens");
            let _ = released.recv();
            drop(turn);
        });
        (release, thread)
    }

    fn wait_for_waiting(scheduler: &Scheduler, count: usize) {
        for _ in 0..2000 {
            if scheduler.waiting() == count {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("{} waiting, expected {count}", scheduler.waiting());
    }

    #[test]
    fn turns_are_granted_in_the_order_they_were_asked_for() {
        let scheduler = Arc::new(Scheduler::new(1));
        let (order, granted) = mpsc::channel();
        let holder = scheduler.acquire();
        let mut contenders = Vec::new();
        for name in 0..8 {
            contenders.push(contender(&scheduler, name, &order));
            // Each one is queued before the next asks, so the order is known.
            wait_for_waiting(&scheduler, name + 1);
        }
        assert!(granted.try_recv().is_err(), "nobody runs while the turn is held");
        drop(holder);
        for (name, (release, thread)) in contenders.into_iter().enumerate() {
            assert_eq!(granted.recv_timeout(Duration::from_secs(30)), Ok(name));
            assert!(granted.try_recv().is_err(), "one turn at a time");
            release.send(()).expect("the contender waits");
            thread.join().expect("no panic");
        }
        assert_eq!(scheduler.granted(), 9);
        assert_eq!(scheduler.waiting(), 0);
    }

    #[test]
    fn a_worker_that_asks_again_goes_behind_those_already_waiting() {
        let scheduler = Arc::new(Scheduler::new(1));
        let (order, granted) = mpsc::channel();
        // The noisy session holds the turn; a quiet one asks.
        let noisy = scheduler.acquire();
        let (release_quiet, quiet) = contender(&scheduler, 1, &order);
        wait_for_waiting(&scheduler, 1);
        // The noisy session ends its quantum and asks again at once.
        drop(noisy);
        let again = {
            let scheduler = Arc::clone(&scheduler);
            let order = order.clone();
            std::thread::spawn(move || {
                let _turn = scheduler.acquire();
                order.send(0).expect("the test listens");
            })
        };
        assert_eq!(granted.recv_timeout(Duration::from_secs(30)), Ok(1), "the quiet one first");
        wait_for_waiting(&scheduler, 1);
        release_quiet.send(()).expect("the contender waits");
        assert_eq!(granted.recv_timeout(Duration::from_secs(30)), Ok(0));
        quiet.join().expect("no panic");
        again.join().expect("no panic");
    }

    #[test]
    fn as_many_turns_run_at_once_as_there_are_permits() {
        let scheduler = Arc::new(Scheduler::new(3));
        let (order, granted) = mpsc::channel();
        let contenders: Vec<_> = (0..5).map(|name| contender(&scheduler, name, &order)).collect();
        let mut running = Vec::new();
        for _ in 0..3 {
            running.push(granted.recv_timeout(Duration::from_secs(30)).expect("a turn"));
        }
        wait_for_waiting(&scheduler, 2);
        assert!(granted.try_recv().is_err(), "the fourth waits for a permit");
        for (release, _) in &contenders {
            release.send(()).expect("the contender waits or has not asked yet");
        }
        for (_, thread) in contenders {
            thread.join().expect("no panic");
        }
        assert_eq!(granted.try_iter().count(), 2);
        assert_eq!((scheduler.granted(), scheduler.waiting()), (5, 0));
    }

    #[test]
    fn zero_permits_means_one() {
        let scheduler = Scheduler::new(0);
        drop(scheduler.acquire());
        drop(scheduler.acquire());
        assert_eq!(scheduler.granted(), 2);
    }
}

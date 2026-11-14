//! Linux and macOS: termination signals (spec §6.7, §11.4).
//!
//! `SIGINT`, `SIGTERM`, and `SIGHUP` get a signal handler that does the only thing a signal
//! handler may safely do: it writes the signal number, one byte, to a pipe (the "self-pipe").
//! A dedicated thread reads the pipe and runs the callback, so the callback is ordinary code
//! on an ordinary stack. Bytes leave the pipe in the order in which they were written, which
//! makes delivery serial and ordered.
//!
//! # The pipe is the record of what belongs to whom
//!
//! Installing writes a [`BEGIN`] mark, dropping writes an [`END`] mark, and the delivery
//! thread takes the callback of the next handler from [`EPOCHS`] at every `BEGIN`. So a
//! signal byte between two marks belongs to exactly one handler:
//!
//! * a signal that the handler function consumed before the drop is still delivered to the
//!   callback of the dropped handler, after `drop` has returned. It cannot be given back to
//!   the OS (its default action did not run and will not), and it is never delivered to a
//!   handler that is installed later;
//! * a byte outside every pair of marks comes from a signal that was caught while the handler
//!   was being dropped (the handler function had started, its write landed after `END`). The
//!   previous action is back in place by then, so the delivery thread raises the signal
//!   again and that action decides.
//!
//! # Details that matter
//!
//! * The pipe and the thread are created by the first install and live as long as the
//!   process. The handler function may run at any moment on any thread, also during a drop;
//!   a descriptor that is never closed can never be written to after it was closed, or after
//!   its number was reused.
//! * The write end is non-blocking. If 64 KiB of undelivered events ever pile up behind a
//!   callback that does not return (16 KiB on macOS), further signals are dropped.
//! * The kernel merges signals of the same kind that are pending at the same time. Signals of
//!   different kinds are never merged, here or there.
//! * A signal that is ignored at install time stays ignored, and is not restored on drop.
//!   Actions are exchanged with one `sigaction` call each, so no other thread's change can
//!   be lost between a read and a write; an ignored signal is put back at once, and one that
//!   is caught in between is discarded by the delivery thread ([`Epoch::ignored`]).
//! * Dropping the handler puts back the actions that were in place before, unless other code
//!   has replaced ours in the meantime; then that code's action is left alone, and the
//!   handler function does nothing if that code calls it ([`ARMED`]).
//! * **`fork`.** Both ends of the pipe are close-on-exec, and `exec` resets handled signals
//!   to their default action, so child programs are not affected. Between `fork` and `exec`
//!   the child still has the handler function and the pipe; the function compares the
//!   process ID and, in a child, takes the signal's default action instead of writing into
//!   the parent's pipe.
//!   A forked child that does not call `exec` cannot install a handler of its own.
//! * If the delivery thread cannot read the pipe any more, it puts the previous actions back
//!   before it ends, so that signals are not swallowed, and later installs fail.
//!
//! # What only a run on Linux and macOS can show (pending CI)
//!
//! This file is compile-checked on the Windows development machine. Its tests, and those in
//! `tests/control.rs`, have to run in CI, which must also exercise: a run under `nohup`
//! (`SIGHUP` stays ignored, the tests skip visibly); a child program started while a handler
//! is installed (default actions after `exec`, no descriptor of the pipe inherited); a signal
//! sent to a child between `fork` and `exec`.

use std::collections::VecDeque;
use std::io::{self, Read};
use std::mem::MaybeUninit;
use std::os::fd::AsRawFd;
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use libc::c_int;
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};

use super::{Callback, ControlEvent};

/// The signals that ask the process to stop.
const SIGNALS: [c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

/// The mark that a handler was installed: the bytes after it belong to the next handler in
/// [`EPOCHS`]. No signal has this number (signal numbers are below 65).
const BEGIN: u8 = 0xFE;

/// The mark that the handler was dropped.
const END: u8 = 0xFF;

/// How long a mark may wait for room in a full pipe: 100 attempts, 10 ms apart.
const MARK_ATTEMPTS: u32 = 100;

/// The write end of the self-pipe as a raw descriptor, for the handler function. `-1` until
/// the pipe exists; never changed afterwards.
static WAKE_FD: AtomicI32 = AtomicI32::new(-1);

/// The process that owns the pipe and the delivery thread. A child created by `fork` has a
/// different ID and must not write into the pipe.
static OWNER_PID: AtomicI32 = AtomicI32::new(0);

/// Whether the handler function writes at all: from just before the actions are installed
/// until just after they are put back. Outside that time the function can only be running
/// because other code kept its address and calls it; it then does nothing.
static ARMED: AtomicBool = AtomicBool::new(false);

/// Set when the delivery thread has ended. Nothing would be delivered any more.
static DEAD: AtomicBool = AtomicBool::new(false);

/// Owns the write end of the self-pipe for the life of the process. `None` until the first
/// install.
static PIPE: Mutex<Option<io::PipeWriter>> = Mutex::new(None);

/// The handlers whose [`BEGIN`] mark is in the pipe and has not been read yet, oldest first.
static EPOCHS: Mutex<VecDeque<Arc<Epoch>>> = Mutex::new(VecDeque::new());

/// The signal actions that the live handler replaced, to be put back.
static SAVED: Mutex<Vec<(c_int, libc::sigaction)>> = Mutex::new(Vec::new());

/// Held while an install exchanges the signal actions. The delivery thread passes through it
/// before every delivery, so that it sees [`Epoch::ignored`] complete.
static SETTLE: Mutex<()> = Mutex::new(());

/// One installed handler, as the delivery thread sees it.
struct Epoch {
    callback: Arc<Callback>,
    /// One bit per entry of [`SIGNALS`] that was ignored when the handler was installed. Such
    /// a signal can only have been caught in the instant between the exchange of its action
    /// and the restoring of "ignore"; it is discarded.
    ignored: AtomicU32,
}

/// What [`install`] did. The state is in the statics of this module.
#[derive(Debug)]
pub(super) struct Installed;

fn lock<T>(mutex: &'static Mutex<T>) -> MutexGuard<'static, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Maps a signal number to an event. `None` for signals this module does not handle.
fn event_for(signal: c_int) -> Option<ControlEvent> {
    match signal {
        libc::SIGINT => Some(ControlEvent::Interrupt),
        libc::SIGTERM => Some(ControlEvent::Terminate),
        libc::SIGHUP => Some(ControlEvent::Close),
        _ => None,
    }
}

/// The bit of `signal` in [`Epoch::ignored`]; zero for other signals.
fn bit(signal: c_int) -> u32 {
    SIGNALS.iter().position(|&known| known == signal).map_or(0, |index| 1 << index)
}

/// The address of the calling thread's `errno`.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn errno_location() -> *mut c_int {
    // SAFETY: no preconditions; returns the valid address of the thread-local `errno`.
    unsafe { libc::__errno_location() }
}

/// The address of the calling thread's `errno`.
#[cfg(any(target_vendor = "apple", target_os = "freebsd"))]
fn errno_location() -> *mut c_int {
    // SAFETY: no preconditions; returns the valid address of the thread-local `errno`.
    unsafe { libc::__error() }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    target_os = "freebsd"
)))]
compile_error!(
    "console-platform::control: the name of the errno accessor is not known for this target"
);

/// The handler function. Runs on whatever thread the kernel picks, at any point of its
/// execution, so it uses only async-signal-safe operations: atomic loads, `getpid`, `write`,
/// `signal`, `raise`, and reading and writing `errno`.
extern "C" fn on_signal(signal: c_int) {
    let errno = errno_location();
    // SAFETY: `errno` is the valid address of this thread's `errno`.
    let saved = unsafe { *errno };
    // SAFETY: `getpid` is async-signal-safe and has no preconditions.
    if unsafe { libc::getpid() } != OWNER_PID.load(Ordering::Relaxed) {
        // A child between `fork` and `exec` (or one that never calls `exec`). The pipe and
        // the delivery thread belong to the parent; this process has neither. What the
        // signal means here is its default action. The signal is blocked while its handler
        // runs, so the raised one is taken when this function returns.
        // SAFETY: `signal` and `raise` are async-signal-safe; `signal` is one of the
        // catchable signals this function was installed for.
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
        }
    } else if ARMED.load(Ordering::Relaxed) {
        let fd = WAKE_FD.load(Ordering::Relaxed);
        // Signal numbers handled here are below 65; zero is no signal and the reader skips it.
        let byte = u8::try_from(signal).unwrap_or(0);
        // SAFETY: `write` is async-signal-safe. `fd` is the write end of a pipe that is
        // never closed (`ARMED` is only set after the pipe exists), and the buffer is one
        // readable byte. The descriptor is non-blocking; a full pipe fails with EAGAIN and
        // the event is dropped (see the module documentation).
        let _ = unsafe { libc::write(fd, (&raw const byte).cast(), 1) };
    }
    // The interrupted code must not see an `errno` that this handler changed.
    // SAFETY: as above.
    unsafe { *errno = saved };
}

/// The address of [`on_signal`] as `sigaction` stores it.
fn handler_address() -> libc::sighandler_t {
    on_signal as extern "C" fn(c_int) as libc::sighandler_t
}

/// The action that routes a signal to [`on_signal`].
fn our_action() -> libc::sigaction {
    // SAFETY: all-zero bytes are a valid `sigaction`: integers, a signal set that is
    // initialised below, and (on Linux) an optional function pointer.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = handler_address();
    // Interrupted system calls are restarted: code that does not expect EINTR keeps working.
    action.sa_flags = libc::SA_RESTART;
    // SAFETY: `sa_mask` is a valid, writable signal set.
    unsafe { libc::sigemptyset(&raw mut action.sa_mask) };
    action
}

/// Installs `action` for `signal` and returns the action it replaced, in one call: no change
/// by another thread can fall between reading the old action and writing the new one.
fn exchange_action(signal: c_int, action: &libc::sigaction) -> io::Result<libc::sigaction> {
    let mut previous = MaybeUninit::<libc::sigaction>::uninit();
    // SAFETY: `action` is a valid `sigaction` and `previous` a valid out-pointer. When the
    // action is ours, the function it names is async-signal-safe and lives as long as the
    // process.
    if unsafe { libc::sigaction(signal, action, previous.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `sigaction` succeeded and filled the structure in.
    Ok(unsafe { previous.assume_init() })
}

/// Puts back the actions in `saved`, each with one exchange. An action that is no longer
/// ours was installed by other code after us: it is put back in turn and stays.
fn restore_actions(saved: &mut Vec<(c_int, libc::sigaction)>) {
    for (signal, previous) in saved.drain(..) {
        match exchange_action(signal, &previous) {
            Ok(replaced) if replaced.sa_sigaction == handler_address() => {}
            Ok(replaced) => {
                tracing::debug!(signal, "the signal action was replaced by other code; kept");
                if let Err(error) = exchange_action(signal, &replaced) {
                    tracing::warn!(signal, %error, "cannot put back the other code's action");
                }
            }
            Err(error) => tracing::warn!(signal, %error, "cannot restore the signal action"),
        }
    }
}

/// Writes a mark to the pipe from ordinary code. Unlike a signal byte, a mark must not be
/// lost, so a full pipe is waited for, for a bounded time.
fn write_mark(mark: u8) -> io::Result<()> {
    let fd = WAKE_FD.load(Ordering::Relaxed);
    for _ in 0..MARK_ATTEMPTS {
        // SAFETY: `fd` is the open, never closed write end of the pipe (the callers run
        // after `ensure_delivery_thread`), and the buffer is one readable byte.
        if unsafe { libc::write(fd, (&raw const mark).cast(), 1) } == 1 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => {}
            io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(10)),
            _ => return Err(error),
        }
    }
    Err(io::Error::new(io::ErrorKind::WouldBlock, "the control event pipe stays full"))
}

/// Creates the self-pipe and starts the delivery thread, once per process.
fn ensure_delivery_thread() -> io::Result<()> {
    if DEAD.load(Ordering::Relaxed) {
        return Err(io::Error::other("the control event delivery thread has ended"));
    }
    let mut pipe = lock(&PIPE);
    if pipe.is_some() {
        return Ok(());
    }
    // Both ends are close-on-exec (the standard library sees to that).
    let (reader, writer) = io::pipe()?;
    fcntl_setfl(&writer, fcntl_getfl(&writer)? | OFlags::NONBLOCK)?;
    std::thread::Builder::new()
        .name("console-control".to_owned())
        .spawn(move || deliver(reader))?;
    OWNER_PID.store(std::process::id().cast_signed(), Ordering::Relaxed);
    WAKE_FD.store(writer.as_raw_fd(), Ordering::Relaxed);
    *pipe = Some(writer);
    Ok(())
}

/// Drops a value whose destructor is foreign code, containing a panic.
fn release<T>(value: T) {
    if panic::catch_unwind(AssertUnwindSafe(move || drop(value))).is_err() {
        tracing::error!("the destructor of a control event callback panicked");
    }
}

/// The delivery thread: reads marks and signal numbers from the pipe and runs the callback
/// for one event at a time.
fn deliver(mut pipe: io::PipeReader) {
    let mut current: Option<Arc<Epoch>> = None;
    let mut buffer = [0u8; 64];
    let error = loop {
        let length = match pipe.read(&mut buffer) {
            // Cannot happen: the write end is never closed.
            Ok(0) => break io::Error::from(io::ErrorKind::UnexpectedEof),
            Ok(length) => length,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => break error,
        };
        for &byte in &buffer[..length] {
            match byte {
                BEGIN => {
                    let next = lock(&EPOCHS).pop_front();
                    release(std::mem::replace(&mut current, next));
                }
                END => release(current.take()),
                signal => deliver_signal(c_int::from(signal), current.as_deref()),
            }
        }
    };
    // Nobody reads the pipe from here on. Signals must not disappear into it: the previous
    // actions come back, the handler function stops writing, and installs fail.
    DEAD.store(true, Ordering::Relaxed);
    restore_actions(&mut lock(&SAVED));
    ARMED.store(false, Ordering::Relaxed);
    tracing::error!(%error, "cannot read control events; the previous signal actions are back");
}

/// Handles one signal byte: `epoch` is the handler it belongs to, if any.
fn deliver_signal(signal: c_int, epoch: Option<&Epoch>) {
    let Some(event) = event_for(signal) else { return };
    match epoch {
        Some(epoch) => {
            // Wait for an install that is exchanging the actions right now: afterwards
            // `ignored` is complete. The guard is released before the callback runs.
            drop(lock(&SETTLE));
            if epoch.ignored.load(Ordering::Relaxed) & bit(signal) == 0 {
                super::run(Arc::clone(&epoch.callback), event);
            }
        }
        None => {
            // Caught while the handler was being dropped; its byte landed after the `END`
            // mark. The actions were put back before that mark was written, so raising the
            // signal again hands it to whatever is in place now. It cannot come straight
            // back here: the handler function only writes while `ARMED` is set, and then a
            // `BEGIN` mark of a new handler is already in the pipe before this byte's copy.
            tracing::debug!(signal, "signal caught during the drop of the handler; raised again");
            // SAFETY: `raise` has no preconditions; `signal` is one of the three catchable
            // signals of this module.
            unsafe { libc::raise(signal) };
        }
    }
}

/// Routes the stop signals to the delivery thread. On failure nothing stays changed.
pub(super) fn install(_generation: u64, callback: Arc<Callback>) -> io::Result<Installed> {
    ensure_delivery_thread()?;
    let epoch = Arc::new(Epoch { callback, ignored: AtomicU32::new(0) });
    // The queue first, then the mark: when the delivery thread reads the mark, the entry is
    // there. Installs do not overlap (the parent module's slot), so the order of the queue
    // is the order of the marks.
    lock(&EPOCHS).push_back(Arc::clone(&epoch));
    if let Err(error) = write_mark(BEGIN) {
        // Without the mark the delivery thread will never ask for the entry.
        let unused = lock(&EPOCHS).pop_back();
        drop(unused); // not the last reference to the callback: `epoch` is another
        return Err(error);
    }
    let exchanged = {
        let _settle = lock(&SETTLE);
        let mut saved = lock(&SAVED);
        // Armed before the first action is in place: a signal that arrives in the middle of
        // this block is not lost.
        ARMED.store(true, Ordering::Relaxed);
        let result = exchange_actions(&epoch, &mut saved);
        if result.is_err() {
            restore_actions(&mut saved);
            ARMED.store(false, Ordering::Relaxed);
        }
        result
    };
    if let Err(error) = exchanged {
        end_epoch();
        return Err(error);
    }
    Ok(Installed)
}

/// Installs our action for every stop signal, remembering the old one. A signal that was
/// ignored gets "ignore" back at once and is noted in the epoch.
fn exchange_actions(epoch: &Epoch, saved: &mut Vec<(c_int, libc::sigaction)>) -> io::Result<()> {
    let ours = our_action();
    for signal in SIGNALS {
        let previous = exchange_action(signal, &ours)?;
        if previous.sa_sigaction == libc::SIG_IGN {
            epoch.ignored.fetch_or(bit(signal), Ordering::Relaxed);
            exchange_action(signal, &previous)?;
        } else {
            saved.push((signal, previous));
        }
    }
    Ok(())
}

/// Writes the [`END`] mark of the live handler.
fn end_epoch() {
    if let Err(error) = write_mark(END) {
        // Only with a pipe that stays full of undelivered signals. The delivery thread then
        // keeps the callback until the next handler's mark arrives.
        tracing::warn!(%error, "cannot mark the end of the control handler in the event pipe");
    }
}

impl Installed {
    /// Restores the previous behaviour; see "Dropping" in the documentation of
    /// [`ControlHandler`](super::ControlHandler).
    pub(super) fn restore(&mut self) {
        // 1. The previous actions: a signal that arrives from now on is theirs.
        restore_actions(&mut lock(&SAVED));
        // 2. The handler function stops writing, should other code still call it.
        ARMED.store(false, Ordering::Relaxed);
        // 3. The mark: every signal byte before it belongs to this handler.
        end_epoch();
        // 4. The slot, last: the next handler's `BEGIN` mark can only follow this `END`.
        super::uninstall_callback();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{self, RecvTimeoutError};

    use super::super::ControlHandler;
    use super::super::tests::exclusive;
    use super::*;

    /// Generous: CI machines can be slow.
    const LONG: Duration = Duration::from_secs(10);
    /// Long enough for the delivery thread to do what it is not supposed to do.
    const SHORT: Duration = Duration::from_millis(200);

    fn current_action(signal: c_int) -> libc::sigaction {
        let mut action = MaybeUninit::<libc::sigaction>::uninit();
        // SAFETY: a null new action changes nothing; `action` is a valid out-pointer.
        assert_eq!(unsafe { libc::sigaction(signal, std::ptr::null(), action.as_mut_ptr()) }, 0);
        // SAFETY: `sigaction` succeeded and filled the structure in.
        unsafe { action.assume_init() }
    }

    fn is_ours(signal: c_int) -> bool {
        current_action(signal).sa_sigaction == handler_address()
    }

    /// Raises `signal` in this process, which must have our handler function for it. A test
    /// runner that ignores the signal (`nohup`) makes the test skip instead.
    fn raise(signal: c_int) -> bool {
        if !is_ours(signal) {
            eprintln!("SKIP: signal {signal} is ignored in this process");
            return false;
        }
        // SAFETY: raises a signal whose action is our handler function, in this process only.
        assert_eq!(unsafe { libc::raise(signal) }, 0);
        true
    }

    /// A callback that reports every event and then waits at a gate until the test opens it
    /// (by dropping `release`). Returns `(callback, entered, release)`.
    #[allow(clippy::type_complexity)]
    fn gated() -> (
        impl Fn(ControlEvent) + Send + Sync + 'static,
        mpsc::Receiver<ControlEvent>,
        mpsc::Sender<()>,
    ) {
        let (entered, has_entered) = mpsc::channel();
        let (release, gate) = mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        let callback = move |event| {
            let _ = entered.send(event);
            let _ = gate.lock().unwrap_or_else(PoisonError::into_inner).recv();
        };
        (callback, has_entered, release)
    }

    #[test]
    fn signals_map_to_events_and_marks_are_no_signals() {
        assert_eq!(event_for(libc::SIGINT), Some(ControlEvent::Interrupt));
        assert_eq!(event_for(libc::SIGTERM), Some(ControlEvent::Terminate));
        assert_eq!(event_for(libc::SIGHUP), Some(ControlEvent::Close));
        for other in [0, libc::SIGQUIT, libc::SIGKILL, libc::SIGUSR1, libc::SIGCHLD] {
            assert_eq!(event_for(other), None);
        }
        for signal in SIGNALS {
            assert!(signal > 0 && signal < c_int::from(BEGIN), "{signal}");
            assert_eq!(bit(signal).count_ones(), 1);
        }
        assert_eq!(bit(libc::SIGQUIT), 0);
    }

    #[test]
    fn install_replaces_the_three_actions_and_drop_puts_them_back() {
        let _exclusive = exclusive();
        let before: Vec<_> = SIGNALS.iter().map(|&signal| current_action(signal)).collect();
        let handler = ControlHandler::install(|_| {}).expect("install");
        for (signal, before) in SIGNALS.iter().zip(&before) {
            // A test runner may itself run with a signal ignored (`nohup`).
            assert_eq!(is_ours(*signal), before.sa_sigaction != libc::SIG_IGN, "{signal}");
        }
        assert!(!is_ours(libc::SIGQUIT), "SIGQUIT keeps its default action");
        drop(handler);
        for (signal, before) in SIGNALS.iter().zip(&before) {
            assert_eq!(current_action(*signal).sa_sigaction, before.sa_sigaction, "{signal}");
        }
    }

    #[test]
    fn an_ignored_signal_stays_ignored() {
        let _exclusive = exclusive();
        let mut ignore = current_action(libc::SIGHUP);
        ignore.sa_sigaction = libc::SIG_IGN;
        let before = exchange_action(libc::SIGHUP, &ignore).expect("ignore SIGHUP");

        let (sender, received) = mpsc::channel();
        let handler = ControlHandler::install(move |event| {
            let _ = sender.send(event);
        })
        .expect("install");
        assert_eq!(current_action(libc::SIGHUP).sa_sigaction, libc::SIG_IGN);
        // SAFETY: SIGHUP is ignored in this process right now.
        assert_eq!(unsafe { libc::raise(libc::SIGHUP) }, 0);
        // A byte for it, as if the signal had been caught in the instant of the exchange.
        on_signal(libc::SIGHUP);
        if raise(libc::SIGINT) {
            assert_eq!(received.recv_timeout(LONG).ok(), Some(ControlEvent::Interrupt));
        }
        drop(handler);
        assert_eq!(current_action(libc::SIGHUP).sa_sigaction, libc::SIG_IGN);
        // The iteration ends when the callback is released, after the `END` mark.
        assert_eq!(received.iter().next(), None, "the ignored signal was discarded");

        exchange_action(libc::SIGHUP, &before).expect("restore SIGHUP");
    }

    /// The signals are raised in this process only, and only while the handler is installed.
    #[test]
    fn raised_signals_arrive_in_order_on_the_delivery_thread() {
        let _exclusive = exclusive();
        let (sender, receiver) = mpsc::channel();
        let handler = ControlHandler::install(move |event| {
            let _ = sender.send((event, std::thread::current().name().map(str::to_owned)));
        })
        .expect("install");
        let raised = [libc::SIGHUP, libc::SIGINT, libc::SIGTERM, libc::SIGINT];
        if raised.iter().all(|&signal| raise(signal)) {
            let expected = [
                ControlEvent::Close,
                ControlEvent::Interrupt,
                ControlEvent::Terminate,
                ControlEvent::Interrupt,
            ];
            for event in expected {
                let (seen, thread) = receiver.recv_timeout(LONG).expect("an event");
                assert_eq!(seen, event);
                assert_eq!(thread.as_deref(), Some("console-control"));
            }
        }
        drop(handler);
        // The callback is released once the `END` mark is through.
        assert_eq!(receiver.recv_timeout(LONG).err(), Some(RecvTimeoutError::Disconnected));
    }

    /// A signal that was consumed before the drop is delivered to the dropped handler's
    /// callback, and never to the handler that is installed next.
    #[test]
    fn signals_consumed_before_the_drop_go_to_the_dropped_handler_only() {
        let _exclusive = exclusive();
        let (callback, has_entered, release) = gated();
        let first = ControlHandler::install(callback).expect("install");
        if !(is_ours(libc::SIGTERM) && is_ours(libc::SIGINT) && is_ours(libc::SIGHUP)) {
            eprintln!("SKIP: a stop signal is ignored in this process");
            return;
        }
        assert!(raise(libc::SIGTERM));
        assert_eq!(has_entered.recv_timeout(LONG).ok(), Some(ControlEvent::Terminate));
        // Consumed by the handler function while the callback is busy.
        assert!(raise(libc::SIGINT));
        assert!(raise(libc::SIGHUP));
        drop(first); // does not wait for the callback

        let (sender, received) = mpsc::channel();
        let second = ControlHandler::install(move |event| {
            let _ = sender.send(event);
        })
        .expect("install while the first handler's callback still runs");
        assert!(raise(libc::SIGTERM));

        drop(release);
        assert_eq!(has_entered.recv_timeout(LONG).ok(), Some(ControlEvent::Interrupt));
        assert_eq!(has_entered.recv_timeout(LONG).ok(), Some(ControlEvent::Close));
        assert_eq!(received.recv_timeout(LONG).ok(), Some(ControlEvent::Terminate));
        // The first callback is released after its last signal, and did not run again.
        assert_eq!(has_entered.recv_timeout(LONG).err(), Some(RecvTimeoutError::Disconnected));
        assert!(received.recv_timeout(SHORT).is_err(), "nothing else reached the second");
        drop(second);
    }

    #[test]
    fn a_panicking_callback_is_contained_and_the_module_can_be_called_from_the_callback() {
        let _exclusive = exclusive();
        let (sender, received) = mpsc::channel();
        let handler = ControlHandler::install(move |event| {
            let nested = ControlHandler::install(|_| {}).map(drop).map_err(|error| error.kind());
            let _ = sender.send((event, nested));
            if event == ControlEvent::Interrupt {
                panic!("deliberate panic in a control callback");
            }
        })
        .expect("install");
        if raise(libc::SIGINT) && raise(libc::SIGTERM) {
            let busy = Err(io::ErrorKind::AlreadyExists);
            assert_eq!(received.recv_timeout(LONG).ok(), Some((ControlEvent::Interrupt, busy)));
            assert_eq!(received.recv_timeout(LONG).ok(), Some((ControlEvent::Terminate, busy)));
        }
        drop(handler);
    }

    /// Other code that kept the address of the handler function and calls it after the drop
    /// gets nothing done: no byte is written, so nothing is raised again.
    #[test]
    fn the_handler_function_does_nothing_while_no_handler_is_installed() {
        let _exclusive = exclusive();
        drop(ControlHandler::install(|_| {}).expect("install"));
        assert!(!ARMED.load(Ordering::Relaxed));
        // With the default action in place, a byte for this call would be raised again by the
        // delivery thread and end the test process.
        on_signal(libc::SIGTERM);
        std::thread::sleep(SHORT);
        let (sender, received) = mpsc::channel();
        let handler = ControlHandler::install(move |event| {
            let _ = sender.send(event);
        })
        .expect("install");
        assert!(received.recv_timeout(SHORT).is_err(), "nothing was carried over");
        drop(handler);
    }

    #[test]
    fn marks_fit_the_pipe() {
        let _exclusive = exclusive();
        // Many installs and drops in a row: every mark is consumed, none piles up.
        for _ in 0..200 {
            drop(ControlHandler::install(|_| {}).expect("install"));
        }
        assert!(lock(&SAVED).is_empty());
    }
}

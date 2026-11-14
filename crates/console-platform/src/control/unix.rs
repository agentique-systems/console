//! Linux and macOS: termination signals (spec §6.7, §11.4).
//!
//! `SIGINT`, `SIGTERM`, and `SIGHUP` get a signal handler that does the only thing a signal
//! handler may safely do: it writes the signal number, one byte, to a pipe (the "self-pipe").
//! A dedicated thread reads the pipe and runs the callback, so the callback is ordinary code
//! on an ordinary stack. Bytes leave the pipe in the order in which they were written, which
//! makes delivery serial and ordered.
//!
//! * The pipe and the thread are created by the first install and live as long as the
//!   process. The signal handler may run at any moment on any thread, also while a
//!   [`ControlHandler`](super::ControlHandler) is being dropped; a descriptor that is never
//!   closed can never be written to after it was closed, or after its number was reused.
//! * The write end is non-blocking. If 64 KiB of undelivered events ever pile up behind a
//!   callback that does not return (16 KiB on macOS), further signals are dropped.
//! * The kernel merges signals of the same kind that are pending at the same time. Signals of
//!   different kinds are never merged, here or there.
//! * A signal that is ignored at install time stays ignored, and is not restored on drop.
//! * Dropping the handler puts back the actions that were in place before, unless other code
//!   has replaced ours in the meantime; then that code's action is left alone.
//! * Both ends of the pipe are close-on-exec, and `exec` resets handled signals to their
//!   default action, so child programs are not affected. A child created by `fork` shares the
//!   pipe until it calls `exec`: a signal that reaches it in that window is reported here.

use std::fmt;
use std::io::{self, Read};
use std::mem::MaybeUninit;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Mutex, PoisonError};

use libc::c_int;
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};

use super::ControlEvent;

/// The signals that ask the process to stop.
const SIGNALS: [c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

/// The write end of the self-pipe as a raw descriptor, for the signal handler. `-1` until the
/// pipe exists; never changed afterwards.
static WAKE_FD: AtomicI32 = AtomicI32::new(-1);

/// Owns the write end of the self-pipe for the life of the process. `None` until the first
/// install.
static PIPE: Mutex<Option<io::PipeWriter>> = Mutex::new(None);

/// The signal actions that [`install`] replaced, to be put back by [`Installed::restore`].
pub(super) struct Installed {
    previous: Vec<(c_int, libc::sigaction)>,
}

impl fmt::Debug for Installed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let signals: Vec<c_int> = self.previous.iter().map(|(signal, _)| *signal).collect();
        f.debug_struct("Installed").field("signals", &signals).finish()
    }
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

/// The signal handler. Runs on whatever thread the kernel picks, at any point of its
/// execution, so it uses only async-signal-safe operations: an atomic load, `write`, and
/// reading and writing `errno`.
extern "C" fn on_signal(signal: c_int) {
    let fd = WAKE_FD.load(Ordering::Relaxed);
    if fd < 0 {
        return;
    }
    // Signal numbers handled here are below 256; zero is no signal and is ignored by the reader.
    let byte = u8::try_from(signal).unwrap_or(0);
    let errno = errno_location();
    // SAFETY: `errno` is the valid address of this thread's `errno`.
    let saved = unsafe { *errno };
    // SAFETY: `write` is async-signal-safe. `fd` is the write end of a pipe that is never
    // closed, and the buffer is one readable byte. The descriptor is non-blocking; a full
    // pipe fails with EAGAIN and the event is dropped (see the module documentation).
    let _ = unsafe { libc::write(fd, (&raw const byte).cast(), 1) };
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

/// The current action of `signal`.
fn get_action(signal: c_int) -> io::Result<libc::sigaction> {
    let mut action = MaybeUninit::<libc::sigaction>::uninit();
    // SAFETY: a null new action changes nothing; `action` is a valid out-pointer.
    if unsafe { libc::sigaction(signal, std::ptr::null(), action.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `sigaction` succeeded and filled the structure in.
    Ok(unsafe { action.assume_init() })
}

/// Replaces the action of `signal`.
fn set_action(signal: c_int, action: &libc::sigaction) -> io::Result<()> {
    // SAFETY: `action` is a valid `sigaction`; a null old action is allowed. When the action
    // is ours, the handler it names is async-signal-safe and lives as long as the process.
    if unsafe { libc::sigaction(signal, action, std::ptr::null_mut()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Creates the self-pipe and starts the delivery thread, once per process.
fn ensure_delivery_thread() -> io::Result<()> {
    let mut pipe = PIPE.lock().unwrap_or_else(PoisonError::into_inner);
    if pipe.is_some() {
        return Ok(());
    }
    // Both ends are close-on-exec (the standard library sees to that).
    let (reader, writer) = io::pipe()?;
    fcntl_setfl(&writer, fcntl_getfl(&writer)? | OFlags::NONBLOCK)?;
    std::thread::Builder::new()
        .name("console-control".to_owned())
        .spawn(move || deliver(reader))?;
    WAKE_FD.store(writer.as_raw_fd(), Ordering::Relaxed);
    *pipe = Some(writer);
    Ok(())
}

/// The delivery thread: reads signal numbers from the pipe and runs the callback for one
/// event at a time. Bytes that arrive while no handler is installed are discarded.
fn deliver(mut pipe: io::PipeReader) {
    let mut buffer = [0u8; 64];
    loop {
        match pipe.read(&mut buffer) {
            // Cannot happen: the write end is never closed.
            Ok(0) => return,
            Ok(length) => {
                for &byte in &buffer[..length] {
                    if let Some(event) = event_for(c_int::from(byte)) {
                        super::dispatch(event);
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => {
                tracing::error!(%error, "cannot read control events; none will be delivered");
                return;
            }
        }
    }
}

/// Routes the stop signals to the delivery thread. On failure nothing stays changed.
pub(super) fn install() -> io::Result<Installed> {
    ensure_delivery_thread()?;
    let mut installed = Installed { previous: Vec::new() };
    match installed.replace_actions() {
        Ok(()) => Ok(installed),
        Err(error) => {
            installed.restore();
            Err(error)
        }
    }
}

impl Installed {
    /// Installs our action for every stop signal that is not ignored, remembering the old one.
    fn replace_actions(&mut self) -> io::Result<()> {
        let ours = our_action();
        for signal in SIGNALS {
            let previous = get_action(signal)?;
            if previous.sa_sigaction == libc::SIG_IGN {
                continue;
            }
            set_action(signal, &ours)?;
            self.previous.push((signal, previous));
        }
        Ok(())
    }

    /// Puts back the actions that [`install`] replaced. Does nothing the second time.
    pub(super) fn restore(&mut self) {
        for (signal, previous) in self.previous.drain(..) {
            match get_action(signal) {
                Ok(current) if current.sa_sigaction == handler_address() => {
                    if let Err(error) = set_action(signal, &previous) {
                        tracing::warn!(signal, %error, "cannot restore the signal action");
                    }
                }
                Ok(_) => {
                    tracing::debug!(signal, "the signal action was replaced by other code; kept");
                }
                Err(error) => tracing::warn!(signal, %error, "cannot read the signal action"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::super::ControlHandler;
    use super::super::tests::exclusive;
    use super::*;

    fn is_ours(signal: c_int) -> bool {
        get_action(signal).expect("sigaction").sa_sigaction == handler_address()
    }

    #[test]
    fn signals_map_to_events() {
        assert_eq!(event_for(libc::SIGINT), Some(ControlEvent::Interrupt));
        assert_eq!(event_for(libc::SIGTERM), Some(ControlEvent::Terminate));
        assert_eq!(event_for(libc::SIGHUP), Some(ControlEvent::Close));
        for other in [0, libc::SIGQUIT, libc::SIGKILL, libc::SIGUSR1, libc::SIGCHLD] {
            assert_eq!(event_for(other), None);
        }
    }

    #[test]
    fn install_replaces_the_three_actions_and_drop_puts_them_back() {
        let _exclusive = exclusive();
        let before: Vec<_> =
            SIGNALS.iter().map(|&signal| get_action(signal).expect("sigaction")).collect();
        let handler = ControlHandler::install(|_| {}).expect("install");
        for (signal, before) in SIGNALS.iter().zip(&before) {
            // A test runner may itself run with a signal ignored (`nohup`).
            assert_eq!(is_ours(*signal), before.sa_sigaction != libc::SIG_IGN, "{signal}");
        }
        assert!(!is_ours(libc::SIGQUIT), "SIGQUIT keeps its default action");
        drop(handler);
        for (signal, before) in SIGNALS.iter().zip(&before) {
            let after = get_action(*signal).expect("sigaction");
            assert_eq!(after.sa_sigaction, before.sa_sigaction, "{signal}");
        }
    }

    #[test]
    fn an_ignored_signal_stays_ignored() {
        let _exclusive = exclusive();
        let before = get_action(libc::SIGHUP).expect("sigaction");
        let mut ignore = before;
        ignore.sa_sigaction = libc::SIG_IGN;
        set_action(libc::SIGHUP, &ignore).expect("ignore SIGHUP");

        let handler = ControlHandler::install(|_| {}).expect("install");
        assert_eq!(get_action(libc::SIGHUP).expect("sigaction").sa_sigaction, libc::SIG_IGN);
        drop(handler);
        assert_eq!(get_action(libc::SIGHUP).expect("sigaction").sa_sigaction, libc::SIG_IGN);

        set_action(libc::SIGHUP, &before).expect("restore SIGHUP");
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
        for signal in raised {
            if !is_ours(signal) {
                eprintln!("skipped: signal {signal} is ignored in this process");
                drop(handler);
                return;
            }
        }
        for signal in raised {
            // SAFETY: raises a signal whose action is our handler, in this process only.
            assert_eq!(unsafe { libc::raise(signal) }, 0);
        }
        let expected = [
            ControlEvent::Close,
            ControlEvent::Interrupt,
            ControlEvent::Terminate,
            ControlEvent::Interrupt,
        ];
        for event in expected {
            let (seen, thread) = receiver.recv_timeout(Duration::from_secs(10)).expect("an event");
            assert_eq!(seen, event);
            assert_eq!(thread.as_deref(), Some("console-control"));
        }
        drop(handler);
    }
}

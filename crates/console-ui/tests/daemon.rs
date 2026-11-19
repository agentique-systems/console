//! Headless tests of the window as a client of the daemon (spec §2.2, §3.1, §3.10, §6.8, §7.2,
//! §8.5, §12.2, §1.5 M-09).
//!
//! The pattern is the one of `root_view.rs`: a GPUI app on the test platform, no OS window, a
//! deterministic executor and a simulated clock. The window is opened through
//! [`open_main_window`], which is the production path with the IPC client replaced: the real
//! root view, the real [`DaemonConnection`](console_ui::daemon::DaemonConnection) and the real
//! connection worker run against [`FakeDaemon`], a scripted stand-in that plays the daemon's
//! side of the `Connector`/`Link` seam and records every connection attempt.
//!
//! What is asserted is the text of the last rendered frame ([`RootView::shown`]): a state
//! change that was not followed by a frame would not show up there. The accessible name of
//! each element is that same text; `src/root.rs` asserts it element by element, because the
//! test platform builds no accessibility tree.
//!
//! No daemon, no pipe and no process is started here.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use console_ui::daemon::{
    ConnectError, Connected, Connector, DaemonEvent, DaemonIdentity, INCOMPATIBLE_RETRY_DELAY,
    Link, LinkFuture, RECONNECT_DELAY_CAP, STABLE_CONNECTION, reconnect_delay,
};
use console_ui::{AppOptions, DaemonStatus, RootView, a11y_id, open_main_window};
use gpui::{Bounds, Pixels, TestAppContext, VisualTestContext, WindowHandle, px, size};

// --- the scripted daemon --------------------------------------------------------------------------

/// How the fake answers the next connection attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Mode {
    /// Complete the handshake.
    Accept,
    /// Fail the attempt with this text, as a missing daemon does.
    Refuse(String),
    /// Answer that no protocol version is shared.
    Incompatible(String),
    /// Do not answer until the test calls [`FakeDaemon::release`].
    Hang,
}

struct Inner {
    mode: Mode,
    version: String,
    instance: [u8; 16],
    /// Every connection attempt, in order.
    connects: usize,
    /// The ends of the live connections; sending a reason ends one.
    links: Vec<async_channel::Sender<String>>,
    links_dropped: usize,
    connectors_dropped: usize,
    /// Wakes connection attempts that hang.
    gate: (async_channel::Sender<()>, async_channel::Receiver<()>),
}

/// The scripted daemon. Clones share one state: the test keeps one, the connector another.
#[derive(Clone)]
struct FakeDaemon(Arc<Mutex<Inner>>);

impl FakeDaemon {
    /// A daemon that accepts connections.
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Inner {
            mode: Mode::Accept,
            version: "0.1.0".to_owned(),
            instance: [1; 16],
            connects: 0,
            links: Vec::new(),
            links_dropped: 0,
            connectors_dropped: 0,
            gate: async_channel::unbounded(),
        })))
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().expect("no test panics while it holds the fake")
    }

    fn connector(&self) -> Box<dyn Connector> {
        Box::new(FakeConnector(self.clone()))
    }

    fn set_mode(&self, mode: Mode) {
        self.lock().mode = mode;
    }

    /// Lets one hanging connection attempt go on.
    fn release(&self) {
        self.lock().gate.0.try_send(()).expect("the gate is unbounded");
    }

    /// Ends every live connection with `reason`.
    fn close_links(&self, reason: &str) {
        for link in self.lock().links.drain(..) {
            let _ = link.try_send(reason.to_owned());
        }
    }

    /// The daemon goes away: connections end and new attempts find nobody.
    fn stop(&self) {
        self.set_mode(Mode::Refuse(NOBODY.to_owned()));
        self.close_links("the daemon closed the connection");
    }

    /// A new daemon process serves the channel.
    fn start_fresh(&self, version: &str) {
        let mut inner = self.lock();
        inner.mode = Mode::Accept;
        inner.version = version.to_owned();
        inner.instance = [2; 16];
    }

    fn connects(&self) -> usize {
        self.lock().connects
    }

    fn live_links(&self) -> usize {
        self.lock().links.iter().filter(|link| !link.is_closed()).count()
    }
}

struct FakeConnector(FakeDaemon);

impl Connector for FakeConnector {
    fn connect(&mut self) -> LinkFuture<'_, Result<Connected, ConnectError>> {
        Box::pin(async move {
            let (mode, gate) = {
                let mut inner = self.0.lock();
                inner.connects += 1;
                (inner.mode.clone(), inner.gate.1.clone())
            };
            match mode {
                Mode::Refuse(error) => return Err(ConnectError::Failed(error)),
                Mode::Incompatible(detail) => return Err(ConnectError::Incompatible { detail }),
                Mode::Hang => gate.recv().await.expect("the fake keeps the gate open"),
                Mode::Accept => {}
            }
            let (end, ended) = async_channel::bounded(1);
            let mut inner = self.0.lock();
            inner.links.push(end);
            let daemon =
                DaemonIdentity { version: inner.version.clone(), instance: inner.instance };
            drop(inner);
            // This fake says nothing on a connection and takes no request (`notebook.rs`
            // scripts what the daemon says).
            let (requests, _ignored) = async_channel::bounded(1);
            let link = Box::new(FakeLink { fake: self.0.clone(), ended });
            Ok(Connected { daemon, link, requests })
        })
    }
}

impl Drop for FakeConnector {
    fn drop(&mut self) {
        self.0.lock().connectors_dropped += 1;
    }
}

struct FakeLink {
    fake: FakeDaemon,
    ended: async_channel::Receiver<String>,
}

impl Link for FakeLink {
    fn next(&mut self) -> LinkFuture<'_, Result<DaemonEvent, String>> {
        Box::pin(async move {
            Err(self
                .ended
                .recv()
                .await
                .unwrap_or_else(|_| "the fake dropped the connection".into()))
        })
    }
}

impl Drop for FakeLink {
    fn drop(&mut self) {
        // Dropping the only receiver closes the channel: the fake sees the link as gone.
        self.fake.lock().links_dropped += 1;
    }
}

// --- the window -----------------------------------------------------------------------------------

/// Opens the main window on the test platform with `daemon` in place of the IPC client.
fn open(
    cx: &mut TestAppContext,
    daemon: &FakeDaemon,
) -> (WindowHandle<RootView>, VisualTestContext) {
    // `daemon` in the options is not looked at: the connector is given directly.
    let options = AppOptions { activate: false, ..AppOptions::default() };
    let window = cx
        .update(|cx| open_main_window(cx, &options, Some(daemon.connector())))
        .expect("the test platform can always open a window");
    let cx = VisualTestContext::from_window(window.into(), cx);
    cx.run_until_parked();
    (window, cx)
}

/// The status text of the last frame the window rendered.
fn shown(window: WindowHandle<RootView>, cx: &VisualTestContext) -> String {
    window.read_with(cx, |root, _| root.shown().status.clone()).expect("the window is open")
}

fn render_count(window: WindowHandle<RootView>, cx: &VisualTestContext) -> u64 {
    window.read_with(cx, |root, _| root.render_count()).expect("the window is open")
}

/// The painted bounds of a shell element, which must exist and have a real area.
fn painted(cx: &mut VisualTestContext, selector: &'static str) -> Bounds<Pixels> {
    let bounds =
        cx.debug_bounds(selector).unwrap_or_else(|| panic!("element `{selector}` was not painted"));
    assert!(bounds.size.width > px(0.) && bounds.size.height > px(0.), "{selector}: {bounds:?}");
    bounds
}

/// Delivers the window's pending next-frame callbacks, as the platform does on its next
/// frame, and returns how many there were. The test platform has no frame loop, so a pending
/// callback is exactly a frame that was asked for.
fn deliver_next_frame(cx: &mut VisualTestContext) -> usize {
    cx.update(|window, cx| window.simulate_next_frame(cx))
}

/// Lets `duration` pass on the simulated clock and runs everything that is due.
fn pass(cx: &VisualTestContext, duration: Duration) {
    cx.executor().advance_clock(duration);
    cx.run_until_parked();
}

const CONNECTED: &str = "Daemon: connected (version 0.1.0)";
const NOBODY: &str = "no daemon is running on this channel";

// --- connect and show -----------------------------------------------------------------------------

#[gpui::test]
fn a_connected_window_shows_the_daemon(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new();
    let (window, mut cx) = open(cx, &daemon);

    assert_eq!(shown(window, &cx), CONNECTED);
    let status = window.read_with(&cx, |root, cx| root.daemon_status(cx)).unwrap();
    assert_eq!(status, DaemonStatus::Connected { version: "0.1.0".to_owned() });
    assert_eq!(daemon.connects(), 1);
    assert_eq!(daemon.live_links(), 1);

    // The text is an element of its own, painted where the shell puts it (the title is read off
    // the opened window, the text off the rendered frame).
    assert_eq!(cx.window_title().as_deref(), Some("Console"));
    let status_bar = painted(&mut cx, a11y_id::STATUS_BAR);
    assert!(status_bar.contains(&painted(&mut cx, a11y_id::DAEMON_STATUS).origin));
}

/// Spec §12.1: what the daemon says about itself is data.
#[gpui::test]
fn strings_from_the_daemon_are_shown_sanitised_and_bounded(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new();
    daemon.lock().version = format!("9.9\u{1b}]0;owned\u{7}\u{202e}\n{}", "x".repeat(1 << 20));
    let (window, cx) = open(cx, &daemon);

    let status = shown(window, &cx);
    assert!(status.starts_with("Daemon: connected (version 9.9⟨U+001B⟩]0;owned⟨U+0007⟩"));
    assert!(status.ends_with("…)"), "{status:?}");
    assert!(!status.chars().any(char::is_control), "{status:?}");
    assert!(status.len() < 200, "{} bytes", status.len());
    // The stored status is bounded too: the megabyte is not kept.
    let stored = window.read_with(&cx, |root, cx| root.daemon_status(cx)).unwrap();
    let DaemonStatus::Connected { version } = stored else { panic!("{stored:?}") };
    assert!(version.len() < 200, "{} bytes", version.len());
}

// --- the connection drops, the window reconnects ---------------------------------------------------

#[gpui::test]
fn a_connection_that_worked_is_retried_at_once(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new();
    let (window, cx) = open(cx, &daemon);
    pass(&cx, STABLE_CONNECTION);

    // The connection ends but the daemon is still there (it restarted quickly, or only the
    // pipe broke). No time passes on the clock: the retry needs no timer.
    daemon.close_links("the daemon closed the connection");
    cx.run_until_parked();
    assert_eq!(shown(window, &cx), CONNECTED);
    assert_eq!(daemon.connects(), 2);
    assert_eq!(daemon.live_links(), 1, "the old connection was dropped");
}

#[gpui::test]
fn a_lost_daemon_is_shown_and_a_new_one_is_found(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new();
    let (window, cx) = open(cx, &daemon);
    pass(&cx, STABLE_CONNECTION);

    daemon.stop();
    cx.run_until_parked();
    let status = shown(window, &cx);
    assert!(status.starts_with("Daemon: disconnected, reconnecting (attempt "), "{status}");
    assert!(status.ends_with(NOBODY), "{status}");

    // A new daemon process serves the channel: it is found on the backoff schedule.
    daemon.start_fresh("0.2.0");
    pass(&cx, RECONNECT_DELAY_CAP);
    assert_eq!(shown(window, &cx), "Daemon: connected (version 0.2.0)");
}

#[gpui::test]
fn a_connection_that_ends_at_once_is_retried_with_backoff(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new();
    let (window, cx) = open(cx, &daemon);
    // Every connection is accepted and ended at once: that must not become a tight loop of
    // connections, because such a connection does not count as working.
    for _ in 0..200 {
        daemon.close_links("the daemon sent an unexpected reply");
        pass(&cx, Duration::from_millis(300));
    }
    let attempts = daemon.connects();
    assert!((10..=60).contains(&attempts), "{attempts} connections in a minute");
    assert!(daemon.live_links() <= 1, "no ended connection is kept");
    let status = shown(window, &cx);
    assert!(status == CONNECTED || status.contains("unexpected reply"), "{status}");
}

// --- an incompatible daemon -----------------------------------------------------------------------

#[gpui::test]
fn an_incompatible_daemon_is_explained_and_not_hammered(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new();
    let detail = "The running daemon is older than this window: it speaks protocol major 1, \
                  this window speaks 2.";
    daemon.set_mode(Mode::Incompatible(detail.to_owned()));
    let (window, mut cx) = open(cx, &daemon);

    assert_eq!(shown(window, &cx), format!("Daemon: incompatible. {detail}"));
    assert_eq!(daemon.connects(), 1, "one attempt, and no immediate retry");

    // Five minutes: the worker looks again now and then, never in a loop, and an unchanged
    // answer costs no frame.
    let frames = render_count(window, &cx);
    for _ in 0..300 {
        pass(&cx, Duration::from_secs(1));
        assert_eq!(deliver_next_frame(&mut cx), 0);
    }
    let minutes = 5;
    let expected = 1 + minutes * 60 / INCOMPATIBLE_RETRY_DELAY.as_secs() as usize;
    assert_eq!(daemon.connects(), expected, "one attempt per retry interval");
    assert_eq!(render_count(window, &cx), frames);
    assert_eq!(daemon.live_links(), 0);

    // The daemon is replaced by one this window can talk to: found at the next look.
    daemon.set_mode(Mode::Accept);
    pass(&cx, INCOMPATIBLE_RETRY_DELAY);
    assert_eq!(shown(window, &cx), CONNECTED);
}

// --- idle, backoff, and closing the window ----------------------------------------------------------

/// Spec §1.5 M-09: a connected window does nothing at all.
#[gpui::test]
fn a_connected_window_requests_no_frame(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new();
    let (window, mut cx) = open(cx, &daemon);
    assert_eq!(shown(window, &cx), CONNECTED);
    assert_eq!(deliver_next_frame(&mut cx), 0, "opening the window asks for no further frame");

    let frames = render_count(window, &cx);
    // One minute, a tenth of a second at a time: no timer fires, no attempt is made, no frame
    // is requested and none is rendered.
    for _ in 0..600 {
        pass(&cx, Duration::from_millis(100));
        assert_eq!(deliver_next_frame(&mut cx), 0, "the idle window asked for a frame");
    }
    assert_eq!(render_count(window, &cx), frames);
    assert_eq!(daemon.connects(), 1, "the idle window polled the daemon");
    assert_eq!(shown(window, &cx), CONNECTED);
}

/// Spec §1.5 M-09: without a daemon the only wakeups are the backoff timer's.
#[gpui::test]
fn a_disconnected_window_wakes_only_on_the_backoff_schedule(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new();
    daemon.set_mode(Mode::Refuse(NOBODY.to_owned()));
    let (window, mut cx) = open(cx, &daemon);

    // When each attempt is due: the first connection, then the schedule.
    let horizon = Duration::from_secs(30);
    let mut due = Vec::new();
    let mut at = Duration::ZERO;
    for attempt in 0.. {
        at += reconnect_delay(attempt);
        if at > horizon {
            break;
        }
        due.push(at);
    }
    assert_eq!(due.len(), 12, "two at once, six growing waits, then one per cap");

    // Watch the fake in steps of 50 ms and note when each attempt arrived.
    let step = Duration::from_millis(50);
    let mut seen = vec![Duration::ZERO; daemon.connects()];
    let mut now = Duration::ZERO;
    let mut frames = render_count(window, &cx);
    while now < horizon {
        pass(&cx, step);
        now += step;
        assert_eq!(deliver_next_frame(&mut cx), 0, "a frame was requested at {now:?}");
        let attempts = daemon.connects();
        let new_attempts = attempts - seen.len();
        seen.resize(attempts, now);
        // A frame only when an attempt changed what is shown; never in between.
        let rendered = render_count(window, &cx);
        assert!(rendered - frames <= new_attempts as u64, "an idle frame at {now:?}");
        frames = rendered;
    }
    assert_eq!(seen, due, "attempts happen exactly when the schedule says");

    let last = seen.len() as u32 - 1;
    assert_eq!(
        shown(window, &cx),
        format!("Daemon: disconnected, reconnecting (attempt {}): {NOBODY}", last + 1)
    );
}

/// Spec §3.10: closing the window stops the worker and ends nothing in the daemon.
#[gpui::test]
fn closing_the_window_stops_the_worker_and_leaves_the_daemon_alone(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new();
    let (window, mut cx) = open(cx, &daemon);
    let root = window.entity(&cx).unwrap().downgrade();
    assert_eq!((daemon.live_links(), daemon.lock().links_dropped), (1, 0));

    cx.update(|window, _| window.remove_window());
    cx.run_until_parked();

    assert!(cx.windows().is_empty());
    assert!(root.upgrade().is_none(), "the root view is released with its window");
    // The worker is gone: its connection and its connector were dropped.
    assert_eq!(daemon.lock().links_dropped, 1);
    assert_eq!(daemon.lock().connectors_dropped, 1);
    assert_eq!(daemon.live_links(), 0);
    // And nobody comes back: no reconnect after the window is gone.
    pass(&cx, Duration::from_secs(120));
    assert_eq!(daemon.connects(), 1);
}

#[gpui::test]
fn closing_the_window_while_disconnected_ends_the_retries(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new();
    daemon.set_mode(Mode::Refuse(NOBODY.to_owned()));
    let (_window, mut cx) = open(cx, &daemon);
    pass(&cx, Duration::from_secs(3));
    let attempts = daemon.connects();
    assert!(attempts >= 6, "the worker was retrying: {attempts}");

    cx.update(|window, _| window.remove_window());
    cx.run_until_parked();
    assert_eq!(daemon.lock().connectors_dropped, 1);

    // The daemon appears later; no window is left to connect to it.
    daemon.set_mode(Mode::Accept);
    pass(&cx, Duration::from_secs(120));
    assert_eq!(daemon.connects(), attempts);
    assert_eq!(daemon.live_links(), 0);
}

// --- a slow connect never blocks the window ---------------------------------------------------------

#[gpui::test]
fn a_slow_connect_leaves_the_window_responsive(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new();
    daemon.set_mode(Mode::Hang);
    // `open` returns: opening the window and drawing its first frame did not wait for the
    // daemon.
    let (window, mut cx) = open(cx, &daemon);
    assert_eq!(shown(window, &cx), "Daemon: connecting");
    assert_eq!(daemon.connects(), 1);

    // The window goes on working while the attempt is in progress: it lays out and draws.
    let small = size(px(640.), px(400.));
    cx.simulate_resize(small);
    cx.run_until_parked();
    assert_eq!(painted(&mut cx, a11y_id::STATUS_BAR).bottom(), small.height);
    assert_eq!(painted(&mut cx, a11y_id::STATUS_BAR).right(), small.width);
    painted(&mut cx, a11y_id::DAEMON_STATUS);

    // However long it takes: one attempt, no frame of its own, still "connecting".
    let frames = render_count(window, &cx);
    for _ in 0..60 {
        pass(&cx, Duration::from_secs(1));
        assert_eq!(deliver_next_frame(&mut cx), 0);
    }
    assert_eq!(render_count(window, &cx), frames);
    assert_eq!(daemon.connects(), 1, "a slow attempt is not doubled");
    assert_eq!(shown(window, &cx), "Daemon: connecting");

    // The daemon answers at last.
    daemon.release();
    cx.run_until_parked();
    assert_eq!(shown(window, &cx), CONNECTED);
}

#[gpui::test]
fn closing_the_window_abandons_a_connect_in_progress(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new();
    daemon.set_mode(Mode::Hang);
    let (_window, mut cx) = open(cx, &daemon);
    assert_eq!(daemon.connects(), 1);

    cx.update(|window, _| window.remove_window());
    cx.run_until_parked();
    assert_eq!(daemon.lock().connectors_dropped, 1, "the worker did not wait for the daemon");

    // The answer comes after the window is gone: nobody takes it.
    daemon.release();
    pass(&cx, Duration::from_secs(10));
    assert_eq!(daemon.connects(), 1);
    assert_eq!(daemon.live_links(), 0);
}

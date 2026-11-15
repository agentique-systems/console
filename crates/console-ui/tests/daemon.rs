//! Headless tests of the window as a client of the daemon (spec §6.1, §6.5, §6.7, §4.5, §7.5,
//! §13.2, §2.4 M-07; WP M0-10 required tests 3 to 7).
//!
//! The pattern is the one of `root_view.rs`: a GPUI app on the test platform, no OS window, a
//! deterministic executor and a simulated clock. The window is opened through
//! [`open_main_window`], which is the production path with the IPC client replaced: the
//! real root view, the real [`DaemonConnection`](console_ui::daemon::DaemonConnection) and
//! the real connection worker run against [`FakeDaemon`], a scripted stand-in that plays the
//! daemon's side of the `Connector`/`Link` seam and records every call it gets.
//!
//! What is asserted is the text of the last rendered frame ([`RootView::shown`]): a state
//! change that was not followed by a frame would not show up there. The accessible name of
//! each element is that same text; `src/root.rs` asserts it element by element, because the
//! test platform builds no accessibility tree.
//!
//! No daemon, no pipe and no process is started here.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use console_client::{NewSession, OperationId, SessionInfo};
use console_domain::{DocumentId, ResourceId};
use console_render::document::Request;
use console_ui::daemon::{
    ConnectError, Connected, Connector, DaemonIdentity, INCOMPATIBLE_RETRY_DELAY,
    INSIDE_JOB_WARNING, Link, LinkError, LinkEvent, LinkEvents, LinkFuture, RECONNECT_DELAY_CAP,
    STABLE_CONNECTION, TOY_TICK_INTERVAL_MS, ToyEvent, ToyState, reconnect_delay,
};
use console_ui::{AppOptions, DaemonStatus, RootView, ShellText, a11y_id, open_main_window};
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

/// One call the fake received through the seam, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Call {
    Connect,
    List,
    Create { tick_interval_ms: u32 },
    Subscribe { resource: ResourceId, last_seq: u64 },
}

/// A toy resource of the fake: every value it ever had, and how far back its log reaches.
struct FakeToy {
    id: ResourceId,
    /// `history[i]` is the value after event number `i + 1`.
    history: Vec<u64>,
    /// The lowest sequence number that can still be replayed.
    retained_from: u64,
}

impl FakeToy {
    fn last_seq(&self) -> u64 {
        self.history.len() as u64
    }

    fn value(&self) -> u64 {
        self.history.last().copied().unwrap_or(0)
    }

    /// The daemon's answer to a subscription after `last_seq`, with the events it replays.
    fn answer(&self, last_seq: u64) -> (ToyEvent, Vec<(u64, u64)>) {
        let last = self.last_seq();
        if last_seq == last {
            return (ToyEvent::Replay { resume_seq: last_seq }, Vec::new());
        }
        if last_seq > last || last_seq + 1 < self.retained_from {
            return (ToyEvent::Snapshot { resume_seq: last, value: self.value() }, Vec::new());
        }
        let replay = (last_seq + 1..=last).map(|seq| (seq, self.history[seq as usize - 1]));
        (ToyEvent::Replay { resume_seq: last_seq }, replay.collect())
    }
}

/// A connection the fake has accepted and the worker still holds.
struct LiveLink {
    id: u64,
    events: async_channel::Sender<LinkEvent>,
    subscribed: Vec<ResourceId>,
}

struct Inner {
    mode: Mode,
    version: String,
    pid: u32,
    dies_with_launcher: bool,
    /// When set, every request on a link fails with this text.
    failing_requests: Option<String>,
    /// When set, a request on a link is not answered until the test calls
    /// [`FakeDaemon::release`].
    holding_requests: bool,
    toys: Vec<FakeToy>,
    links: Vec<LiveLink>,
    next_link: u64,
    calls: Vec<Call>,
    links_dropped: usize,
    connectors_dropped: usize,
    /// Wakes connection attempts that hang and requests that are held.
    gate: (async_channel::Sender<()>, async_channel::Receiver<()>),
}

/// The scripted daemon. Clones share one state: the test keeps one, the connector another.
#[derive(Clone)]
struct FakeDaemon(Arc<Mutex<Inner>>);

impl FakeDaemon {
    /// A daemon that accepts connections and has no resource.
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Inner {
            mode: Mode::Accept,
            version: "0.1.0".to_owned(),
            pid: 4242,
            dies_with_launcher: false,
            failing_requests: None,
            holding_requests: false,
            toys: Vec::new(),
            links: Vec::new(),
            next_link: 0,
            calls: Vec::new(),
            links_dropped: 0,
            connectors_dropped: 0,
            gate: async_channel::unbounded(),
        })))
    }

    /// A daemon with one toy resource that has already had `events` events (values 1, 2, …).
    fn with_toy(events: u64) -> (Self, ResourceId) {
        let daemon = Self::new();
        let id = daemon.add_toy(events);
        (daemon, id)
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().expect("no test panics while it holds the fake")
    }

    fn connector(&self) -> Box<dyn Connector> {
        Box::new(FakeConnector(self.clone()))
    }

    fn add_toy(&self, events: u64) -> ResourceId {
        let id = ResourceId::new();
        self.lock().toys.push(FakeToy { id, history: (1..=events).collect(), retained_from: 1 });
        id
    }

    fn set_mode(&self, mode: Mode) {
        self.lock().mode = mode;
    }

    /// Lets one hanging connection attempt, or one held request, go on.
    fn release(&self) {
        self.lock().gate.0.try_send(()).expect("the gate is unbounded");
    }

    /// The counter changes by one; subscribed connections are sent the event.
    fn bump(&self, toy: ResourceId) -> (u64, u64) {
        let mut inner = self.lock();
        let entry = inner.toys.iter_mut().find(|entry| entry.id == toy).expect("a known toy");
        let value = entry.value() + 1;
        entry.history.push(value);
        let seq = entry.last_seq();
        for link in inner.links.iter().filter(|link| link.subscribed.contains(&toy)) {
            let _ = link.events.try_send(LinkEvent::Toy { resource: toy, seq, value });
        }
        (seq, value)
    }

    /// Forgets the event log of `toy`: a client that is behind gets a snapshot.
    fn prune(&self, toy: ResourceId) {
        let mut inner = self.lock();
        let entry = inner.toys.iter_mut().find(|entry| entry.id == toy).expect("a known toy");
        entry.retained_from = entry.last_seq() + 1;
    }

    /// Sends `event` to every live connection, whatever it is subscribed to.
    fn send(&self, event: &LinkEvent) {
        for link in &self.lock().links {
            let _ = link.events.try_send(event.clone());
        }
    }

    /// Ends every live connection with `reason`. The resources stay.
    fn close_links(&self, reason: &str) {
        for link in self.lock().links.drain(..) {
            let _ = link.events.try_send(LinkEvent::Closed(reason.to_owned()));
        }
    }

    /// The daemon goes away: connections end and new attempts find nobody.
    fn stop(&self) {
        self.set_mode(Mode::Refuse("no daemon is running on this channel".to_owned()));
        self.close_links("the daemon closed the connection");
    }

    /// A new daemon process serves the channel: another PID, and none of the old resources.
    fn start_fresh(&self, pid: u32) {
        let mut inner = self.lock();
        inner.mode = Mode::Accept;
        inner.pid = pid;
        inner.toys.clear();
    }

    fn calls(&self) -> Vec<Call> {
        self.lock().calls.clone()
    }

    fn connects(&self) -> usize {
        self.lock().calls.iter().filter(|call| **call == Call::Connect).count()
    }

    fn live_links(&self) -> usize {
        self.lock().links.len()
    }

    /// The current state of `toy`, as a client that is up to date holds it.
    fn toy(&self, toy: ResourceId) -> ToyState {
        let inner = self.lock();
        let entry = inner.toys.iter().find(|entry| entry.id == toy).expect("a known toy");
        ToyState { resource: toy, value: entry.value(), seq: entry.last_seq() }
    }

    fn toy_ids(&self) -> Vec<ResourceId> {
        self.lock().toys.iter().map(|toy| toy.id).collect()
    }
}

struct FakeConnector(FakeDaemon);

impl Connector for FakeConnector {
    fn connect(&mut self) -> LinkFuture<'_, Result<Connected, ConnectError>> {
        Box::pin(async move {
            let (mode, gate) = {
                let mut inner = self.0.lock();
                inner.calls.push(Call::Connect);
                (inner.mode.clone(), inner.gate.1.clone())
            };
            match mode {
                Mode::Refuse(error) => return Err(ConnectError::Failed(error)),
                Mode::Incompatible(detail) => return Err(ConnectError::Incompatible { detail }),
                Mode::Hang => gate.recv().await.expect("the fake keeps the gate open"),
                Mode::Accept => {}
            }
            let (events, receiver) = async_channel::unbounded();
            let mut inner = self.0.lock();
            let id = inner.next_link;
            inner.next_link += 1;
            inner.links.push(LiveLink { id, events, subscribed: Vec::new() });
            let daemon = DaemonIdentity {
                version: inner.version.clone(),
                pid: inner.pid,
                dies_with_launcher: inner.dies_with_launcher,
                instance: None,
            };
            drop(inner);
            Ok(Connected {
                link: Box::new(FakeLink { fake: self.0.clone(), id, daemon }),
                events: Box::new(FakeEvents(receiver)),
            })
        })
    }
}

/// The event half of a fake connection.
struct FakeEvents(async_channel::Receiver<LinkEvent>);

impl LinkEvents for FakeEvents {
    fn next_event(&mut self) -> LinkFuture<'_, LinkEvent> {
        Box::pin(async move {
            match self.0.recv().await {
                Ok(event) => event,
                Err(_) => LinkEvent::Closed("the fake dropped the connection".to_owned()),
            }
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
    id: u64,
    daemon: DaemonIdentity,
}

/// This fake serves the toy resource only: the windows of this file have no shell, so the
/// worker never asks for a session (`src/daemon/tests.rs` has the fake that serves them).
fn no_sessions<T>() -> Result<T, LinkError> {
    Err(LinkError::Failed("the toy fake serves no sessions".to_owned()))
}

impl FakeLink {
    /// Records a request, holds it while the script says so, and fails it if the script says
    /// so. On success the caller answers it.
    async fn request(&self, call: Call) -> Result<(), LinkError> {
        let (held, gate) = {
            let mut inner = self.fake.lock();
            inner.calls.push(call);
            (inner.holding_requests, inner.gate.1.clone())
        };
        if held {
            gate.recv().await.expect("the fake keeps the gate open");
        }
        match self.fake.lock().failing_requests.clone() {
            Some(error) => Err(LinkError::Failed(error)),
            None => Ok(()),
        }
    }
}

impl Link for FakeLink {
    fn daemon(&self) -> DaemonIdentity {
        self.daemon.clone()
    }

    fn toy_list(&self) -> LinkFuture<'_, Result<Vec<ToyState>, LinkError>> {
        Box::pin(async move {
            self.request(Call::List).await?;
            let inner = self.fake.lock();
            Ok(inner
                .toys
                .iter()
                .map(|toy| ToyState { resource: toy.id, value: toy.value(), seq: toy.last_seq() })
                .collect())
        })
    }

    fn toy_create(&self, tick_interval_ms: u32) -> LinkFuture<'_, Result<ResourceId, LinkError>> {
        Box::pin(async move {
            self.request(Call::Create { tick_interval_ms }).await?;
            let mut inner = self.fake.lock();
            let id = ResourceId::new();
            inner.toys.push(FakeToy { id, history: Vec::new(), retained_from: 1 });
            Ok(id)
        })
    }

    fn toy_subscribe(
        &self,
        resource: ResourceId,
        last_seq: u64,
    ) -> LinkFuture<'_, Result<ToyEvent, LinkError>> {
        Box::pin(async move {
            self.request(Call::Subscribe { resource, last_seq }).await?;
            let mut inner = self.fake.lock();
            let Some(toy) = inner.toys.iter().find(|toy| toy.id == resource) else {
                return Err(LinkError::NotFound);
            };
            let (answer, replay) = toy.answer(last_seq);
            let id = self.id;
            let link = inner.links.iter_mut().find(|link| link.id == id).expect("a live link");
            link.subscribed.push(resource);
            // The answer is returned first; the replayed events follow on the event stream.
            for (seq, value) in replay {
                let _ = link.events.try_send(LinkEvent::Toy { resource, seq, value });
            }
            Ok(answer)
        })
    }

    fn session_create(
        &self,
        _: OperationId,
        _: NewSession,
    ) -> LinkFuture<'static, Result<SessionInfo, LinkError>> {
        Box::pin(async { no_sessions() })
    }

    fn session_resize(
        &self,
        _: ResourceId,
        _: u16,
        _: u16,
    ) -> LinkFuture<'static, Result<(), LinkError>> {
        Box::pin(async { no_sessions() })
    }

    fn session_subscribe(&self) -> Result<(), LinkError> {
        no_sessions()
    }

    fn document(&self, _: &Request) -> Result<(), LinkError> {
        no_sessions()
    }

    fn document_unsubscribe(&self, _: DocumentId) -> Result<(), LinkError> {
        no_sessions()
    }

    fn send_input(&self, _: OperationId, _: ResourceId, _: &[u8]) -> Result<(), LinkError> {
        no_sessions()
    }
}

impl Drop for FakeLink {
    fn drop(&mut self) {
        let mut inner = self.fake.lock();
        inner.links_dropped += 1;
        let id = self.id;
        inner.links.retain(|link| link.id != id);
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

/// The text of the last frame the window rendered.
fn shown(window: WindowHandle<RootView>, cx: &VisualTestContext) -> ShellText {
    window.read_with(cx, |root, _| root.shown().clone()).expect("the window is open")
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
/// callback is exactly a frame that was asked for (see `terminal_grid.rs`).
fn deliver_next_frame(cx: &mut VisualTestContext) -> usize {
    cx.update(|window, cx| window.simulate_next_frame(cx))
}

/// Lets `duration` pass on the simulated clock and runs everything that is due.
fn pass(cx: &VisualTestContext, duration: Duration) {
    cx.executor().advance_clock(duration);
    cx.run_until_parked();
}

const CONNECTED: &str = "Daemon: connected (version 0.1.0, PID 4242)";
const NOBODY: &str = "no daemon is running on this channel";

// --- required test 3: connect, show, follow -------------------------------------------------------

#[gpui::test]
fn a_connected_window_shows_the_daemon_and_follows_its_resource(cx: &mut TestAppContext) {
    let (daemon, toy) = FakeDaemon::with_toy(5);
    let (window, mut cx) = open(cx, &daemon);

    // The status line names the daemon's version and PID; the resource shows value and number.
    assert_eq!(
        shown(window, &cx),
        ShellText {
            status: CONNECTED.to_owned(),
            toy: "Toy resource: value 5, sequence 5".to_owned(),
            warning: None,
            ..ShellText::default()
        }
    );
    let status = window.read_with(&cx, |root, cx| root.daemon_status(cx)).unwrap();
    assert_eq!(status, DaemonStatus::Connected { version: "0.1.0".to_owned(), pid: 4242 });
    // The listed resource was taken as it is and followed from its current event on.
    assert_eq!(
        daemon.calls(),
        [Call::Connect, Call::List, Call::Subscribe { resource: toy, last_seq: 5 }]
    );

    // Both texts are elements of their own, painted where the shell puts them (STATUS F-5: the
    // title is read off the opened window, the text off the rendered frame).
    assert_eq!(cx.window_title().as_deref(), Some("Console"));
    let status_bar = painted(&mut cx, a11y_id::STATUS_BAR);
    let content = painted(&mut cx, a11y_id::CONTENT);
    assert!(status_bar.contains(&painted(&mut cx, a11y_id::DAEMON_STATUS).origin));
    assert!(content.contains(&painted(&mut cx, a11y_id::TOY).origin));
    assert_eq!(cx.debug_bounds(a11y_id::DAEMON_WARNING), None, "no warning applies");

    // Every event of the daemon is one change of the text, and one frame.
    for expected in 6..=9u64 {
        let before = render_count(window, &cx);
        assert_eq!(daemon.bump(toy), (expected, expected));
        cx.run_until_parked();
        assert_eq!(
            shown(window, &cx).toy,
            format!("Toy resource: value {expected}, sequence {expected}")
        );
        assert_eq!(render_count(window, &cx), before + 1);
    }
    assert_eq!(window.read_with(&cx, |root, cx| root.toy(cx)).unwrap(), Some(daemon.toy(toy)));
    assert_eq!(shown(window, &cx).status, CONNECTED, "the status did not change");
    assert_eq!(daemon.connects(), 1);
}

#[gpui::test]
fn a_daemon_without_a_resource_is_asked_to_create_one(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new();
    let (window, cx) = open(cx, &daemon);

    let created = daemon.toy_ids();
    assert_eq!(created.len(), 1, "exactly one resource was created");
    assert_eq!(
        daemon.calls(),
        [
            Call::Connect,
            Call::List,
            Call::Create { tick_interval_ms: TOY_TICK_INTERVAL_MS },
            Call::Subscribe { resource: created[0], last_seq: 0 },
        ]
    );
    assert_eq!(TOY_TICK_INTERVAL_MS, 1000, "the brief asks for a tick of one second");
    assert_eq!(shown(window, &cx).toy, "Toy resource: value 0, sequence 0");

    daemon.bump(created[0]);
    cx.run_until_parked();
    assert_eq!(shown(window, &cx).toy, "Toy resource: value 1, sequence 1");
}

#[gpui::test]
fn the_first_listed_resource_is_followed_and_others_are_ignored(cx: &mut TestAppContext) {
    let (daemon, first) = FakeDaemon::with_toy(3);
    let second = daemon.add_toy(40);
    let (window, cx) = open(cx, &daemon);
    assert_eq!(shown(window, &cx).toy, "Toy resource: value 3, sequence 3");

    // An event of a resource this window did not subscribe to changes nothing and costs no
    // frame, even if a daemon sends it.
    let frames = render_count(window, &cx);
    daemon.bump(second);
    daemon.send(&LinkEvent::Toy { resource: second, seq: 4, value: 99 });
    cx.run_until_parked();
    assert_eq!(shown(window, &cx).toy, "Toy resource: value 3, sequence 3");
    assert_eq!(render_count(window, &cx), frames);
    assert_eq!(daemon.connects(), 1, "a foreign event is no reason to reconnect");

    daemon.bump(first);
    cx.run_until_parked();
    assert_eq!(shown(window, &cx).toy, "Toy resource: value 4, sequence 4");
}

#[gpui::test]
fn a_daemon_inside_the_launchers_job_is_announced_with_a_warning(cx: &mut TestAppContext) {
    let (daemon, _toy) = FakeDaemon::with_toy(1);
    daemon.lock().dies_with_launcher = true;
    let (window, mut cx) = open(cx, &daemon);

    assert_eq!(shown(window, &cx).warning, Some(INSIDE_JOB_WARNING));
    assert_eq!(shown(window, &cx).status, CONNECTED);
    let status_bar = painted(&mut cx, a11y_id::STATUS_BAR);
    let warning = painted(&mut cx, a11y_id::DAEMON_WARNING);
    let status = painted(&mut cx, a11y_id::DAEMON_STATUS);
    assert!(status_bar.contains(&warning.origin));
    assert!(warning.right() <= status.left(), "the warning does not cover the status");
}

/// Spec §13.2: what the daemon says about itself is data.
#[gpui::test]
fn strings_from_the_daemon_are_shown_sanitised_and_bounded(cx: &mut TestAppContext) {
    let (daemon, _toy) = FakeDaemon::with_toy(1);
    daemon.lock().version = format!("9.9\u{1b}]0;owned\u{7}\u{202e}\n{}", "x".repeat(1 << 20));
    let (window, cx) = open(cx, &daemon);

    let status = shown(window, &cx).status;
    assert!(status.starts_with("Daemon: connected (version 9.9⟨U+001B⟩]0;owned⟨U+0007⟩"));
    assert!(status.ends_with("…, PID 4242)"), "{status:?}");
    assert!(!status.chars().any(char::is_control), "{status:?}");
    assert!(status.len() < 200, "{} bytes", status.len());
    // The stored status is bounded too: the megabyte is not kept.
    let stored = window.read_with(&cx, |root, cx| root.daemon_status(cx)).unwrap();
    let DaemonStatus::Connected { version, .. } = stored else { panic!("{stored:?}") };
    assert!(version.len() < 200, "{} bytes", version.len());
}

// --- required test 4: the link drops, the window resumes ------------------------------------------

/// Connects, applies three live events, and lets the connection live long enough to count as
/// working. Returns the last applied sequence number.
fn connected_at_eight(
    cx: &mut TestAppContext,
) -> (FakeDaemon, ResourceId, WindowHandle<RootView>, VisualTestContext) {
    let (daemon, toy) = FakeDaemon::with_toy(5);
    let (window, cx) = open(cx, &daemon);
    for _ in 0..3 {
        daemon.bump(toy);
    }
    pass(&cx, STABLE_CONNECTION);
    assert_eq!(shown(window, &cx).toy, "Toy resource: value 8, sequence 8");
    (daemon, toy, window, cx)
}

#[gpui::test]
fn a_lost_connection_is_resumed_by_replay(cx: &mut TestAppContext) {
    let (daemon, toy, window, cx) = connected_at_eight(cx);

    daemon.stop();
    cx.run_until_parked();
    // The loss is shown, with the reason of the last failed attempt, and the value is marked
    // as no longer live. The first retry was immediate; the second one is being waited for.
    assert_eq!(
        shown(window, &cx),
        ShellText {
            status: format!("Daemon: disconnected, reconnecting (attempt 2): {NOBODY}"),
            toy: "Toy resource: value 8, sequence 8 (last known)".to_owned(),
            warning: None,
            ..ShellText::default()
        }
    );
    assert_eq!(daemon.connects(), 2, "the first connection and one immediate retry");

    // The resource belongs to the daemon and goes on without this window (spec §4.5).
    daemon.bump(toy);
    daemon.bump(toy);
    cx.run_until_parked();
    assert!(shown(window, &cx).toy.contains("sequence 8"), "nothing arrives without a link");

    daemon.set_mode(Mode::Accept);
    pass(&cx, reconnect_delay(2));
    // Back, by itself, and without a gap: the subscription named the last applied event, and
    // the two missed events were replayed.
    assert_eq!(
        shown(window, &cx),
        ShellText {
            status: CONNECTED.to_owned(),
            toy: "Toy resource: value 10, sequence 10".to_owned(),
            warning: None,
            ..ShellText::default()
        }
    );
    assert_eq!(
        daemon.calls()[3..],
        [Call::Connect, Call::Connect, Call::Subscribe { resource: toy, last_seq: 8 }],
        "a refused attempt, then a resumed subscription without listing again"
    );

    // The stream continues live.
    daemon.bump(toy);
    cx.run_until_parked();
    assert_eq!(shown(window, &cx).toy, "Toy resource: value 11, sequence 11");
    assert_eq!(window.read_with(&cx, |root, cx| root.toy(cx)).unwrap(), Some(daemon.toy(toy)));
}

#[gpui::test]
fn a_lost_connection_is_resumed_by_snapshot_when_the_log_was_pruned(cx: &mut TestAppContext) {
    let (daemon, toy, window, cx) = connected_at_eight(cx);

    daemon.stop();
    cx.run_until_parked();
    for _ in 0..50 {
        daemon.bump(toy);
    }
    daemon.prune(toy);
    daemon.set_mode(Mode::Accept);
    pass(&cx, reconnect_delay(2));

    // The daemon could not replay events 9 to 58, so it answered with the state at 58.
    assert_eq!(shown(window, &cx).status, CONNECTED);
    assert_eq!(shown(window, &cx).toy, "Toy resource: value 58, sequence 58");
    assert_eq!(daemon.calls().last(), Some(&Call::Subscribe { resource: toy, last_seq: 8 }));

    // After a snapshot the stream continues with the next event.
    daemon.bump(toy);
    cx.run_until_parked();
    assert_eq!(shown(window, &cx).toy, "Toy resource: value 59, sequence 59");
}

#[gpui::test]
fn a_connection_that_worked_is_retried_at_once(cx: &mut TestAppContext) {
    let (daemon, toy, window, cx) = connected_at_eight(cx);

    // The connection ends but the daemon is still there (it restarted quickly, or only the
    // pipe broke). No time passes on the clock: the retry needs no timer.
    daemon.close_links("the daemon closed the connection");
    daemon.bump(toy);
    cx.run_until_parked();

    assert_eq!(shown(window, &cx).status, CONNECTED);
    assert_eq!(shown(window, &cx).toy, "Toy resource: value 9, sequence 9");
    assert_eq!(
        daemon.calls()[3..],
        [Call::Connect, Call::Subscribe { resource: toy, last_seq: 8 }]
    );
}

/// Found by the real end-to-end run: between the new connection and the answer to its
/// subscription the window still holds the copy from before, which may even belong to a
/// resource the new daemon does not have. It must not look live in that moment.
#[gpui::test]
fn an_old_value_is_not_shown_as_live_before_the_subscription_is_answered(cx: &mut TestAppContext) {
    let (daemon, toy, window, cx) = connected_at_eight(cx);

    // The connection is replaced at once, but the daemon takes its time with the subscription.
    daemon.lock().holding_requests = true;
    daemon.close_links("the daemon closed the connection");
    daemon.bump(toy);
    cx.run_until_parked();
    assert_eq!(
        shown(window, &cx),
        ShellText {
            status: CONNECTED.to_owned(),
            toy: "Toy resource: value 8, sequence 8 (last known)".to_owned(),
            warning: None,
            ..ShellText::default()
        }
    );
    assert_eq!(daemon.calls().last(), Some(&Call::Subscribe { resource: toy, last_seq: 8 }));

    // The answer arrives: the copy is live again, and current.
    daemon.lock().holding_requests = false;
    daemon.release();
    cx.run_until_parked();
    assert_eq!(shown(window, &cx).toy, "Toy resource: value 9, sequence 9");
    let live = |cx: &VisualTestContext| {
        window.read_with(cx, |root, cx| root.connection().unwrap().read(cx).toy_is_live()).unwrap()
    };
    assert!(live(&cx));

    // And when the connection goes, so does "live", with the status.
    daemon.stop();
    cx.run_until_parked();
    assert!(!live(&cx));
    assert!(shown(window, &cx).toy.ends_with("(last known)"));
}

#[gpui::test]
fn a_new_daemon_without_the_resource_gets_a_new_one(cx: &mut TestAppContext) {
    let (daemon, old, window, cx) = connected_at_eight(cx);

    // The daemon was stopped and a new process serves the channel: its resources are new.
    daemon.close_links("the daemon closed the connection");
    daemon.start_fresh(5151);
    cx.run_until_parked();

    assert_eq!(shown(window, &cx).status, "Daemon: connected (version 0.1.0, PID 5151)");
    let created = daemon.toy_ids();
    assert_eq!(created.len(), 1);
    assert_ne!(created[0], old);
    assert_eq!(
        daemon.calls()[3..],
        [
            Call::Connect,
            // The resource this window followed is asked for first, with its last event.
            Call::Subscribe { resource: old, last_seq: 8 },
            Call::List,
            Call::Create { tick_interval_ms: TOY_TICK_INTERVAL_MS },
            Call::Subscribe { resource: created[0], last_seq: 0 },
        ]
    );
    // Nothing of the old resource's state is carried over to the new one.
    assert_eq!(shown(window, &cx).toy, "Toy resource: value 0, sequence 0");
    daemon.bump(created[0]);
    cx.run_until_parked();
    assert_eq!(shown(window, &cx).toy, "Toy resource: value 1, sequence 1");
}

#[gpui::test]
fn a_gap_in_the_stream_is_repaired_by_subscribing_again(cx: &mut TestAppContext) {
    let (daemon, toy, window, cx) = connected_at_eight(cx);

    // Events 9 and 10 happen, but this connection is only sent number 10.
    daemon.lock().links[0].subscribed.clear();
    daemon.bump(toy);
    let (seq, value) = daemon.bump(toy);
    daemon.send(&LinkEvent::Toy { resource: toy, seq, value });
    cx.run_until_parked();

    // Event 10 was not applied on top of 8. The worker connected again and asked for
    // everything after 8; the replay brought 9 and 10.
    assert_eq!(shown(window, &cx).status, CONNECTED);
    assert_eq!(shown(window, &cx).toy, "Toy resource: value 10, sequence 10");
    assert_eq!(
        daemon.calls()[3..],
        [Call::Connect, Call::Subscribe { resource: toy, last_seq: 8 }]
    );
    assert_eq!(daemon.live_links(), 1, "the connection with the gap was dropped");
}

#[gpui::test]
fn a_duplicate_event_changes_nothing_and_costs_no_frame(cx: &mut TestAppContext) {
    let (daemon, toy, window, cx) = connected_at_eight(cx);
    let frames = render_count(window, &cx);

    for seq in [1, 7, 8] {
        daemon.send(&LinkEvent::Toy { resource: toy, seq, value: 999 });
    }
    cx.run_until_parked();

    assert_eq!(shown(window, &cx).toy, "Toy resource: value 8, sequence 8");
    assert_eq!(render_count(window, &cx), frames);
    assert_eq!(daemon.connects(), 1, "a duplicate is no reason to reconnect");
}

#[gpui::test]
fn a_closed_event_stream_is_resumed_like_a_lost_connection(cx: &mut TestAppContext) {
    let (daemon, toy, window, cx) = connected_at_eight(cx);

    // The client library closed the receiver because it fell behind: events were lost.
    daemon.lock().links[0].subscribed.clear();
    daemon.bump(toy);
    daemon.send(&LinkEvent::Closed("the event stream fell behind and was closed".to_owned()));
    cx.run_until_parked();

    assert_eq!(shown(window, &cx).status, CONNECTED);
    assert_eq!(shown(window, &cx).toy, "Toy resource: value 9, sequence 9");
    assert_eq!(daemon.calls().last(), Some(&Call::Subscribe { resource: toy, last_seq: 8 }));
}

#[gpui::test]
fn a_failing_request_is_shown_and_retried_with_backoff(cx: &mut TestAppContext) {
    let (daemon, _toy) = FakeDaemon::with_toy(5);
    daemon.lock().failing_requests = Some("the daemon sent an unexpected reply".to_owned());
    let (window, cx) = open(cx, &daemon);

    // The handshake works every time, the first request never does. That must not become a
    // tight loop of connections: such a connection does not count as working.
    assert_eq!(daemon.connects(), 2, "the first attempt and the immediate retry");
    let status = shown(window, &cx).status;
    assert_eq!(
        status,
        "Daemon: disconnected, reconnecting (attempt 2): cannot attach to the toy resource: \
         the daemon sent an unexpected reply"
    );
    pass(&cx, Duration::from_secs(60));
    let attempts = daemon.connects();
    assert!((10..=20).contains(&attempts), "{attempts} connections in a minute");
    assert_eq!(daemon.live_links(), 0, "no failed connection is kept");

    // Once requests work again, the window recovers by itself.
    daemon.lock().failing_requests = None;
    pass(&cx, RECONNECT_DELAY_CAP);
    assert_eq!(shown(window, &cx).status, CONNECTED);
    assert_eq!(shown(window, &cx).toy, "Toy resource: value 5, sequence 5");
}

// --- required test 5: an incompatible daemon ------------------------------------------------------

#[gpui::test]
fn an_incompatible_daemon_is_explained_and_not_hammered(cx: &mut TestAppContext) {
    let (daemon, _toy) = FakeDaemon::with_toy(5);
    let detail = "The running daemon is older than this window: it speaks protocol major 1, \
                  this window speaks 2.";
    daemon.set_mode(Mode::Incompatible(detail.to_owned()));
    let (window, mut cx) = open(cx, &daemon);

    assert_eq!(shown(window, &cx).status, format!("Daemon: incompatible. {detail}"));
    assert_eq!(shown(window, &cx).toy, "Toy resource: none");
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
    assert_eq!(shown(window, &cx).status, CONNECTED);
    assert_eq!(shown(window, &cx).toy, "Toy resource: value 5, sequence 5");
}

// --- required test 6: idle, backoff, and closing the window ---------------------------------------

/// Spec §2.4 M-07: a connected window whose resource is quiet does nothing at all.
#[gpui::test]
fn a_connected_window_with_a_quiet_resource_requests_no_frame(cx: &mut TestAppContext) {
    let (daemon, _toy) = FakeDaemon::with_toy(5);
    let (window, mut cx) = open(cx, &daemon);
    assert_eq!(shown(window, &cx).status, CONNECTED);
    assert_eq!(deliver_next_frame(&mut cx), 0, "opening the window asks for no further frame");

    let frames = render_count(window, &cx);
    let calls = daemon.calls();
    // One minute, a tenth of a second at a time: no timer fires, nothing is asked of the
    // daemon, no frame is requested and none is rendered.
    for _ in 0..600 {
        pass(&cx, Duration::from_millis(100));
        assert_eq!(deliver_next_frame(&mut cx), 0, "the idle window asked for a frame");
    }
    assert_eq!(render_count(window, &cx), frames);
    assert_eq!(daemon.calls(), calls, "the idle window polled the daemon");
    assert_eq!(shown(window, &cx).status, CONNECTED);
}

/// Spec §2.4 M-07: without a daemon the only wakeups are the backoff timer's.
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
        shown(window, &cx).status,
        format!("Daemon: disconnected, reconnecting (attempt {}): {NOBODY}", last + 1)
    );
    assert_eq!(daemon.calls().len(), seen.len(), "nothing but connection attempts");
}

/// Spec §4.5: closing the window stops the worker and ends nothing in the daemon.
#[gpui::test]
fn closing_the_window_stops_the_worker_and_leaves_the_daemon_alone(cx: &mut TestAppContext) {
    let (daemon, toy, window, mut cx) = connected_at_eight(cx);
    let root = window.entity(&cx).unwrap().downgrade();
    let calls = daemon.calls();
    assert_eq!((daemon.live_links(), daemon.lock().links_dropped), (1, 0));

    cx.update(|window, _| window.remove_window());
    cx.run_until_parked();

    assert!(cx.windows().is_empty());
    assert!(root.upgrade().is_none(), "the root view is released with its window");
    // The worker is gone: its connection and its connector were dropped.
    assert_eq!(daemon.lock().links_dropped, 1);
    assert_eq!(daemon.lock().connectors_dropped, 1);
    assert_eq!(daemon.live_links(), 0);
    // It sent nothing on its way out. The seam has no request that stops the daemon or
    // destroys a resource, and no other request was made either.
    assert_eq!(daemon.calls(), calls);
    assert!(
        calls
            .iter()
            .all(|call| matches!(call, Call::Connect | Call::List | Call::Subscribe { .. })),
        "{calls:?}"
    );

    // The resource is the daemon's: it is still there and still counts.
    assert_eq!(daemon.toy_ids(), [toy]);
    assert_eq!(daemon.bump(toy), (9, 9));
    // And nobody comes back for it: no reconnect after the window is gone.
    pass(&cx, Duration::from_secs(120));
    assert_eq!(daemon.calls(), calls);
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

// --- required test 7: a slow connect never blocks the window ---------------------------------------

#[gpui::test]
fn a_slow_connect_leaves_the_window_responsive(cx: &mut TestAppContext) {
    let (daemon, toy) = FakeDaemon::with_toy(5);
    daemon.set_mode(Mode::Hang);
    // `open` returns: opening the window and drawing its first frame did not wait for the
    // daemon.
    let (window, mut cx) = open(cx, &daemon);

    assert_eq!(
        shown(window, &cx),
        ShellText {
            status: "Daemon: connecting".to_owned(),
            toy: "Toy resource: none".to_owned(),
            warning: None,
            ..ShellText::default()
        }
    );
    assert_eq!(daemon.calls(), [Call::Connect]);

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
    assert_eq!(shown(window, &cx).status, "Daemon: connecting");

    // The daemon answers at last.
    daemon.release();
    cx.run_until_parked();
    assert_eq!(shown(window, &cx).status, CONNECTED);
    assert_eq!(shown(window, &cx).toy, "Toy resource: value 5, sequence 5");
    assert_eq!(daemon.calls()[1..], [Call::List, Call::Subscribe { resource: toy, last_seq: 5 }]);
}

#[gpui::test]
fn closing_the_window_abandons_a_connect_in_progress(cx: &mut TestAppContext) {
    let (daemon, _toy) = FakeDaemon::with_toy(5);
    daemon.set_mode(Mode::Hang);
    let (_window, mut cx) = open(cx, &daemon);
    assert_eq!(daemon.calls(), [Call::Connect]);

    cx.update(|window, _| window.remove_window());
    cx.run_until_parked();
    assert_eq!(daemon.lock().connectors_dropped, 1, "the worker did not wait for the daemon");

    // The answer comes after the window is gone: nobody takes it, nothing is subscribed.
    daemon.release();
    pass(&cx, Duration::from_secs(10));
    assert_eq!(daemon.calls(), [Call::Connect]);
    assert_eq!(daemon.live_links(), 0);
}

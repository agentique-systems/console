//! The connection worker: one task that owns the connection to the daemon (spec §6.1, §6.5,
//! §6.7, §7.1).
//!
//! It connects, attaches to the toy resource and, when the window has a shell, to its
//! terminal session ([`Terminal`]); it applies the daemon's events and publishes what the
//! window should show, hands the session view its messages in the daemon's order, and sends
//! the view's requests. When the connection ends, for whatever reason, it connects again and
//! resumes after the last event it applied, so the window never shows a state the daemon did
//! not have and never misses one silently.
//!
//! # The loop, in five lines
//!
//! 1. Wait for the backoff timer ([`reconnect_delay`]); connect; attach the toy resource.
//! 2. Subscribe to the session events; attach the session (or create it) once they are listed.
//! 3. Wait for whichever comes first: the next event of the connection (a stream item, an
//!    input reply, a toy event, the end), the next command of the window, the end of a
//!    create request, the end of a resize. Never poll.
//! 4. Take it in; send what does not wait; hand the window its messages, in order.
//! 5. At the end of the connection: count the failure, publish, and go to 1.
//!
//! # What wakes it (spec §2.4 M-07)
//!
//! Only those things. A connected window whose resource and session are quiet runs no code at
//! all, and a window without a daemon wakes up once per backoff interval.
//!
//! # What it never does (spec §4.5)
//!
//! It never stops the daemon, never destroys a resource and never ends a session; the
//! [`Link`] trait has no such request. When the window closes, the task is dropped: the
//! connection closes and the daemon, its resources and its sessions carry on.

use std::future::{Future, poll_fn};
use std::pin::pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::Poll;
use std::time::Instant;

use console_client::SessionInfo;
use gpui::BackgroundExecutor;

use super::backoff::{INCOMPATIBLE_RETRY_DELAY, STABLE_CONNECTION, reconnect_delay};
use super::link::{
    ConnectError, Connected, Connector, Link, LinkError, LinkEvent, LinkEvents, LinkFuture,
};
use super::status::{DaemonStatus, INSIDE_JOB_WARNING};
use super::terminal::{Command, Control, Terminal, TerminalShown, ToView};
use super::toy::{Applied, ToyEvent, ToyState, apply_toy_event};
use super::watch;
use crate::session::SessionRequest;

/// The tick period of a toy resource this window creates, in milliseconds: one event per
/// second, which is also the highest timer rate spec §2.4 M-07 allows an idle daemon.
pub const TOY_TICK_INTERVAL_MS: u32 = 1000;

/// Everything the window shows about its daemon: a projection of daemon state (spec §7.1).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Projection {
    /// The connection status.
    pub status: DaemonStatus,
    /// The window's copy of the toy resource, once it has attached to one. It is kept while
    /// the connection is down: the next subscription resumes after its sequence number.
    pub toy: Option<ToyState>,
    /// Whether a subscription keeps [`toy`](Self::toy) current right now. False from the
    /// moment a connection ends until the next subscription is answered: in between the copy
    /// is the last state that was seen, and may belong to a resource that no longer exists.
    pub toy_live: bool,
    /// A warning that stays visible while it applies.
    pub warning: Option<&'static str>,
    /// The window's terminal session; `None` for a window without a shell.
    pub terminal: Option<TerminalShown>,
}

impl Projection {
    /// What a window shows before its worker has done anything.
    pub(crate) fn connecting() -> Self {
        Self {
            status: DaemonStatus::Connecting { attempt: 1 },
            toy: None,
            toy_live: false,
            warning: None,
            terminal: None,
        }
    }
}

/// The worker's ends of the queues between it and the window.
pub(crate) struct Channels {
    /// Commands of the window, bounded (see `DaemonTransport`).
    pub commands: async_channel::Receiver<Command>,
    /// Messages for the session view, in order. Bounded: when the window falls behind, the
    /// worker waits, the client's stream fills, and the connection is resumed by sequence
    /// number (spec §6.5 "Reliability").
    pub to_view: async_channel::Sender<ToView>,
    /// Bytes of input in the command queue; the worker takes off what it takes out.
    pub queued_input: Arc<AtomicUsize>,
    /// The window's control requests, taken on every turn of the loop.
    pub control: Arc<Mutex<Control>>,
}

impl Channels {
    /// The control requests the window made since the last look.
    fn take_control(&self) -> Vec<Command> {
        self.control.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

/// How one connection ended.
enum SessionEnd {
    /// The window is gone: nobody takes what the worker publishes.
    WindowClosed,
    /// The daemon speaks no protocol version this window speaks.
    Incompatible(String),
    /// The attempt failed, or the connection was lost. `connected_at` is when the handshake
    /// completed, if it did.
    Failed { error: String, connected_at: Option<Instant> },
}

/// Runs until the window is gone (the task is dropped, or nobody takes its updates).
pub(crate) async fn run(
    mut connector: Box<dyn Connector>,
    executor: BackgroundExecutor,
    updates: watch::Sender<Projection>,
    channels: Channels,
) {
    let mut terminal = connector.shell().map(Terminal::new);
    let mut shown = Projection::connecting();
    shown.terminal = terminal.as_ref().map(Terminal::shown);
    // Attempts in a row that did not lead to a connection that lasted.
    let mut failures: u32 = 0;
    loop {
        let wait = match shown.status {
            DaemonStatus::Incompatible { .. } => INCOMPATIBLE_RETRY_DELAY,
            _ => reconnect_delay(failures),
        };
        // The only timer of a window without a connection. A zero wait is no timer at all.
        executor.timer(wait).await;

        let mut connection = Connection {
            executor: &executor,
            shown: &mut shown,
            updates: &updates,
            terminal: terminal.as_mut(),
            channels: &channels,
        };
        let end = connection.run(connector.as_mut()).await;
        // Whatever ended the connection ended the subscriptions with it.
        shown.toy_live = false;
        if let Some(terminal) = terminal.as_mut() {
            terminal.on_disconnected();
            shown.terminal = Some(terminal.shown());
        }
        let status = match end {
            SessionEnd::WindowClosed => return,
            SessionEnd::Incompatible(detail) => {
                // Said once when it is found, not at every later look.
                if !matches!(shown.status, DaemonStatus::Incompatible { .. }) {
                    tracing::warn!("the daemon speaks no protocol version this window speaks");
                }
                failures = failures.saturating_add(1);
                DaemonStatus::incompatible(&detail)
            }
            SessionEnd::Failed { error, connected_at } => {
                let lasted = connected_at.map(|at| executor.now().saturating_duration_since(at));
                if lasted.is_some_and(|lasted| lasted >= STABLE_CONNECTION) {
                    // The connection worked: this loss is the first failure, retried at once.
                    failures = 0;
                }
                failures = failures.saturating_add(1);
                tracing::debug!(attempt = failures, "not connected to the daemon; trying again");
                DaemonStatus::reconnecting(failures, &error)
            }
        };
        shown.status = status;
        // Publishing an unchanged projection is free: the window compares before it redraws.
        if !updates.publish(shown.clone()) {
            return;
        }
    }
}

/// What woke the worker.
enum Wake {
    Event(LinkEvent),
    /// `None`: the window dropped its end of the queue.
    Command(Option<Command>),
    Created(Result<SessionInfo, LinkError>),
    Resized(Result<(), LinkError>),
}

/// One connection, from the attempt to its end.
struct Connection<'a> {
    executor: &'a BackgroundExecutor,
    shown: &'a mut Projection,
    updates: &'a watch::Sender<Projection>,
    terminal: Option<&'a mut Terminal>,
    channels: &'a Channels,
}

impl Connection<'_> {
    async fn run(&mut self, connector: &mut dyn Connector) -> SessionEnd {
        let Connected { link, mut events } = match connector.connect().await {
            Ok(connected) => connected,
            Err(ConnectError::Incompatible { detail }) => return SessionEnd::Incompatible(detail),
            Err(ConnectError::Failed(error)) => {
                return SessionEnd::Failed { error, connected_at: None };
            }
        };
        let connected_at = Some(self.executor.now());
        let failed = |error: String| SessionEnd::Failed { error, connected_at };

        let daemon = link.daemon();
        tracing::debug!(daemon_pid = daemon.pid, "connected to the daemon");
        self.shown.status = DaemonStatus::connected(&daemon.version, daemon.pid);
        self.shown.warning = daemon.dies_with_launcher.then_some(INSIDE_JOB_WARNING);
        if !self.updates.publish(self.shown.clone()) {
            return SessionEnd::WindowClosed;
        }

        let mut toy = match attach(link.as_ref(), self.shown.toy).await {
            Ok(toy) => toy,
            Err(error) => return failed(format!("cannot attach to the toy resource: {error}")),
        };
        self.shown.toy = Some(toy);
        self.shown.toy_live = true;
        if !self.updates.publish(self.shown.clone()) {
            return SessionEnd::WindowClosed;
        }

        if let Some(terminal) = self.terminal.as_deref_mut() {
            terminal.on_connected(&daemon);
            if let Err(error) = link.session_subscribe() {
                return failed(format!("cannot follow the sessions: {error}"));
            }
        }

        let mut create: Option<LinkFuture<'static, Result<SessionInfo, LinkError>>> = None;
        let mut resize: Option<LinkFuture<'static, Result<(), LinkError>>> = None;
        let mut commands_first = false;
        loop {
            if let Some(terminal) = self.terminal.as_deref_mut() {
                for command in self.channels.take_control() {
                    terminal.on_command(command, link.as_ref());
                }
            }
            if let Some(end) = self.carry_out(link.as_ref(), &mut create, &mut resize).await {
                return match end {
                    // A reset the view asked for counts as a connection that did not last:
                    // the next attempt waits on the backoff schedule.
                    Some((error, true)) => SessionEnd::Failed { error, connected_at: None },
                    Some((reason, false)) => failed(reason),
                    None => SessionEnd::WindowClosed,
                };
            }
            let takes_commands = self.terminal.as_deref().is_none_or(Terminal::takes_commands);
            commands_first = !commands_first;
            let wake = next_wake(
                events.as_mut(),
                &self.channels.commands,
                takes_commands,
                commands_first,
                &mut create,
                &mut resize,
            )
            .await;
            match wake {
                Wake::Event(LinkEvent::Toy { resource, seq, value })
                    if resource == toy.resource =>
                {
                    match apply_toy_event(&mut toy, &ToyEvent::Changed { seq, value }) {
                        Applied::Ok => {
                            self.shown.toy = Some(toy);
                            if !self.updates.publish(self.shown.clone()) {
                                return SessionEnd::WindowClosed;
                            }
                        }
                        // A replay may overlap with what is applied already.
                        Applied::Duplicate => {}
                        Applied::Gap => {
                            return failed(format!(
                                "events of the toy resource are missing after sequence number {}",
                                toy.seq
                            ));
                        }
                    }
                }
                // Another resource: this window did not subscribe to it.
                Wake::Event(LinkEvent::Toy { .. }) => {}
                Wake::Event(LinkEvent::Closed(reason)) => return failed(reason),
                Wake::Event(LinkEvent::Stream(item)) => {
                    if let Some(terminal) = self.terminal.as_deref_mut() {
                        terminal.on_stream(item, link.as_ref());
                    }
                }
                Wake::Event(LinkEvent::Input(reply)) => {
                    if let Some(terminal) = self.terminal.as_deref_mut() {
                        terminal.on_input_reply(reply, link.as_ref());
                    }
                }
                Wake::Command(None) => return SessionEnd::WindowClosed,
                Wake::Command(Some(command)) => {
                    if let Command::View { request: SessionRequest::Input(bytes), .. } = &command {
                        let taken = bytes.len();
                        let queued = &self.channels.queued_input;
                        let _ = queued.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                            Some(left.saturating_sub(taken))
                        });
                    }
                    if let Some(terminal) = self.terminal.as_deref_mut() {
                        terminal.on_command(command, link.as_ref());
                    }
                }
                Wake::Created(result) => {
                    if let Some(terminal) = self.terminal.as_deref_mut() {
                        terminal.on_created(result, link.as_ref());
                    }
                }
                Wake::Resized(result) => {
                    if let Some(terminal) = self.terminal.as_deref_mut() {
                        terminal.on_resized(result);
                    }
                }
            }
        }
    }

    /// Carries out what the terminal decided: messages for the window (in order), a create
    /// request, a resize, the end of the connection. `Some(None)`: the window is gone;
    /// `Some(Some((reason, back_off)))`: end the connection.
    async fn carry_out(
        &mut self,
        link: &dyn Link,
        create: &mut Option<LinkFuture<'static, Result<SessionInfo, LinkError>>>,
        resize: &mut Option<LinkFuture<'static, Result<(), LinkError>>>,
    ) -> Option<Option<(String, bool)>> {
        let terminal = self.terminal.as_deref_mut()?;
        let step = terminal.take_step();
        let shown = terminal.shown();
        for message in step.to_view {
            // Waits while the window's queue is full: the window takes messages all the time.
            if self.channels.to_view.send(message).await.is_err() {
                return Some(None);
            }
        }
        if let Some((key, request)) = step.create {
            *create = Some(link.session_create(key, request));
        }
        if let Some((session, cols, rows)) = step.resize {
            *resize = Some(link.session_resize(session, cols, rows));
        }
        if self.shown.terminal.as_ref() != Some(&shown) {
            self.shown.terminal = Some(shown);
            if !self.updates.publish(self.shown.clone()) {
                return Some(None);
            }
        }
        step.end.map(|reason| Some((reason, step.back_off)))
    }
}

/// Waits for the first of: the next event, the next command (only when `take_commands`), the
/// end of the create request, the end of the resize. Events and commands take turns at being
/// looked at first, so that neither can starve the other. Nothing is lost by the wait that
/// does not win: both receivers keep what they hold.
async fn next_wake(
    events: &mut dyn LinkEvents,
    commands: &async_channel::Receiver<Command>,
    take_commands: bool,
    commands_first: bool,
    create: &mut Option<LinkFuture<'static, Result<SessionInfo, LinkError>>>,
    resize: &mut Option<LinkFuture<'static, Result<(), LinkError>>>,
) -> Wake {
    let mut event = events.next_event();
    let mut command = pin!(commands.recv());
    poll_fn(|cx| {
        for commands_now in [commands_first, !commands_first] {
            if commands_now {
                if take_commands && let Poll::Ready(command) = command.as_mut().poll(cx) {
                    return Poll::Ready(Wake::Command(command.ok()));
                }
            } else if let Poll::Ready(event) = event.as_mut().poll(cx) {
                return Poll::Ready(Wake::Event(event));
            }
        }
        if let Some(pending) = create.as_mut()
            && let Poll::Ready(result) = pending.as_mut().poll(cx)
        {
            *create = None;
            return Poll::Ready(Wake::Created(result));
        }
        if let Some(pending) = resize.as_mut()
            && let Poll::Ready(result) = pending.as_mut().poll(cx)
        {
            *resize = None;
            return Poll::Ready(Wake::Resized(result));
        }
        Poll::Pending
    })
    .await
}

/// Subscribes to the toy resource and returns the copy the stream continues from.
///
/// A resource the window already follows is resumed after the last event that was applied.
/// If the daemon no longer has it (a new daemon run), or the window follows none yet, the
/// first resource the daemon lists is taken, and one is created only when there is none.
async fn attach(link: &dyn Link, known: Option<ToyState>) -> Result<ToyState, LinkError> {
    if let Some(toy) = known {
        match subscribe(link, toy).await {
            Err(LinkError::NotFound) => tracing::debug!("the daemon no longer has the resource"),
            result => return result,
        }
    }
    let toy = match link.toy_list().await?.into_iter().next() {
        // The listed value and sequence number are a snapshot: subscribing after them asks
        // only for what happened since.
        Some(listed) => listed,
        None => ToyState::unknown(link.toy_create(TOY_TICK_INTERVAL_MS).await?),
    };
    subscribe(link, toy).await
}

/// Subscribes after `toy.seq` and applies the daemon's answer, a replay or a snapshot.
async fn subscribe(link: &dyn Link, mut toy: ToyState) -> Result<ToyState, LinkError> {
    let answer = link.toy_subscribe(toy.resource, toy.seq).await?;
    match apply_toy_event(&mut toy, &answer) {
        Applied::Ok | Applied::Duplicate => Ok(toy),
        Applied::Gap => Err(LinkError::Failed(format!(
            "the daemon resumes the toy resource after a later event than number {}",
            toy.seq
        ))),
    }
}

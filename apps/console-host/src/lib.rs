//! `console-host`: the session host, one process per kernel session (spec §6.1, §6.3, D-04).
//!
//! The host owns its kernel session's live machinery: the pseudoterminal, the kernel and its
//! containment, and one emulator instance (spec §2.2, §5.1). It owns no durable state. It
//! serves one private endpoint for its daemon (spec §6.3, §7.1), registered in the registry
//! directory of its release channel so that a restarted daemon finds it
//! (`console_session::registry`), and it keeps running when its daemon dies: output waits
//! within the daemon's credit and the 8 MB budget, then the kernel blocks until a daemon
//! reconnects and resumes (spec §6.8, §10.3).
//!
//! **Start.** The daemon starts the host detached, outside any job object or process group it
//! could be killed with (`console_session::spawn_host`, spec §6.3, §6.8). The launch spec
//! arrives in `launch`, never on the command line. `--foreground` keeps the host attached to
//! the terminal it was started from, for a debugger (spec §13.5).
//!
//! **End.** The host exits when its kernel session has ended (the kernel exited, could not
//! start, or was never launched and the daemon ended the session) and the daemon has
//! acknowledged everything; or when it is asked to stop ([`serve`]'s `shutdown`), after its
//! kernel was killed.
//!
//! **One daemon at a time.** A new connection replaces the current one: only the daemon that
//! holds its channel's instance lock connects to its hosts (spec §6.8), so a new connection is
//! that daemon after a reconnect. Peers of another user never get a connection (spec §7.1).
//!
//! The loop is a [`console_session::Engine`] driven by one Tokio task on a current-thread
//! runtime, plus the kernel's reader, writer, and waiter threads ([`kernel`]) and one reader
//! and one writer task per connection. Nothing polls: with an idle kernel and no daemon
//! traffic every thread sleeps (spec §1.5 M-09).

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use console_domain::ids::KernelSessionId;
use console_domain::time::Timestamp;
use console_platform::ipc::{
    Connection, FrameReader, FrameWriter, HostEndpoint, IpcError, Listener,
};
use console_platform::registry::{self, Registration};
use console_protocol::Channel;
use console_protocol::common::codec;
use console_protocol::host::pb;
use console_session::Engine;
use console_session::engine::Action;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

pub mod kernel;

use kernel::{Event, Kernel, OUTPUT_CHUNKS, Output};

/// The emulator library of this build (spec §5.7): libghostty-vt with the `ghostty` feature.
#[cfg(feature = "ghostty")]
pub type Screen = console_terminal::GhosttyScreen;
/// The emulator library of this build (spec §5.7): `console-terminal`'s default.
#[cfg(not(feature = "ghostty"))]
pub type Screen = console_terminal::DefaultScreen;

/// The version this host names in its `hello`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Messages from the daemon that may wait for the host's loop before the connection's reader
/// stops reading.
const INCOMING_MESSAGES: usize = 16;

/// Messages for the daemon that may wait for the connection's writer.
const OUTGOING_MESSAGES: usize = 16;

/// What a session host is started with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostOptions {
    /// The release channel of the daemon that started it.
    pub channel: Channel,
    /// The kernel session it serves.
    pub kernel_session: KernelSessionId,
    /// Where it registers (`console_session::registry`).
    pub registry_dir: PathBuf,
}

/// Why the host stopped before its session ended.
#[derive(Debug, thiserror::Error)]
pub enum HostError {
    /// Its endpoint could not be created (another host serves this kernel session, or the
    /// runtime directory is not private).
    #[error("cannot create the endpoint: {0}")]
    Endpoint(#[source] IpcError),
    /// It could not register.
    #[error(transparent)]
    Registry(#[from] registry::RegistryError),
    /// The async runtime could not be built.
    #[error("cannot start the runtime: {0}")]
    Runtime(#[source] std::io::Error),
}

/// Wall-clock time for the engine's timestamps.
fn now() -> Timestamp {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    Timestamp(u64::try_from(since.as_millis()).unwrap_or(u64::MAX))
}

/// Removes the registration when the host stops, on every path.
struct Registered {
    dir: PathBuf,
    kernel_session: KernelSessionId,
}

impl Drop for Registered {
    fn drop(&mut self) {
        if let Err(error) = registry::unregister(&self.dir, self.kernel_session) {
            tracing::warn!(%error, "the registration could not be removed");
        }
    }
}

/// What a connection's tasks report, with the connection's number.
enum Incoming {
    Message(pb::DaemonMessage, u64),
    Closed,
}

/// The sending half of one daemon connection, and its tasks (aborted on drop).
struct Outgoing {
    sender: mpsc::Sender<pb::HostMessage>,
    tasks: [JoinHandle<()>; 2],
}

impl Drop for Outgoing {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// Starts the reader and writer tasks of a new connection numbered `epoch`.
fn start_link(connection: Connection, epoch: u64) -> (mpsc::Receiver<(u64, Incoming)>, Outgoing) {
    let (read, write) = tokio::io::split(connection);
    let (to_loop, incoming) = mpsc::channel(INCOMING_MESSAGES);
    let (sender, mut from_loop) = mpsc::channel::<pb::HostMessage>(OUTGOING_MESSAGES);
    let closed = to_loop.clone();
    let reader = tokio::spawn(async move {
        let mut reader = FrameReader::new(read, codec());
        loop {
            match reader.read_counted::<pb::DaemonMessage>().await {
                Ok(Some((message, len))) => {
                    if to_loop.send((epoch, Incoming::Message(message, len))).await.is_err() {
                        return;
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    tracing::info!(%error, "the daemon connection failed");
                    break;
                }
            }
        }
        let _ = to_loop.send((epoch, Incoming::Closed)).await;
    });
    let writer = tokio::spawn(async move {
        let mut writer = FrameWriter::new(write, codec());
        while let Some(message) = from_loop.recv().await {
            if let Err(error) = writer.write(&message).await {
                tracing::info!(%error, "writing to the daemon failed");
                let _ = closed.send((epoch, Incoming::Closed)).await;
                return;
            }
        }
    });
    (incoming, Outgoing { sender, tasks: [reader, writer] })
}

async fn receive(
    incoming: &mut Option<mpsc::Receiver<(u64, Incoming)>>,
) -> Option<(u64, Incoming)> {
    match incoming {
        Some(incoming) => incoming.recv().await,
        None => std::future::pending().await,
    }
}

/// A place in the writer's queue. Owned, so that no borrow of the connection outlives the
/// `select!` that waits for it.
async fn reserve(
    sender: Option<mpsc::Sender<pb::HostMessage>>,
) -> Option<mpsc::OwnedPermit<pb::HostMessage>> {
    match sender {
        Some(sender) => sender.reserve_owned().await.ok(),
        None => std::future::pending().await,
    }
}

async fn sleep_until(deadline: Option<Timestamp>) {
    match deadline {
        Some(deadline) => {
            let wait = deadline.0.saturating_sub(now().0);
            tokio::time::sleep(Duration::from_millis(wait)).await;
        }
        None => std::future::pending().await,
    }
}

/// Runs the host on a current-thread runtime until its session is over, or until `shutdown`
/// receives a message (the kernel is killed first). Logging is the caller's.
pub fn run(options: &HostOptions, shutdown: mpsc::UnboundedReceiver<()>) -> Result<(), HostError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(HostError::Runtime)?;
    runtime.block_on(serve(options, shutdown))
}

/// Carries out the engine's actions.
fn act(
    engine: &mut Engine<Screen>,
    kernel: &mut Option<Kernel>,
    kernel_session: KernelSessionId,
    output: &mpsc::Sender<Output>,
    events: &mpsc::UnboundedSender<Event>,
) {
    while let Some(action) = engine.poll_action() {
        match action {
            Action::Spawn { launch, size } => {
                match kernel::spawn(&launch, size, kernel_session, output.clone(), events.clone()) {
                    Ok(started) => {
                        *kernel = Some(started);
                        engine.spawned(now());
                    }
                    Err(reason) => engine.spawn_failed(reason, now()),
                }
            }
            Action::Write { bytes, credit } => match kernel.as_ref() {
                Some(kernel) => kernel.write(bytes, credit),
                None => {
                    if let Some(credit) = credit {
                        engine.written(credit);
                    }
                }
            },
            Action::Resize(size) => {
                if let Some(kernel) = kernel.as_ref() {
                    kernel.resize(size);
                }
            }
            Action::Interrupt => {
                if let Some(kernel) = kernel.as_ref() {
                    kernel.interrupt();
                }
            }
            Action::Terminate => {
                if let Some(kernel) = kernel.as_ref() {
                    kernel.terminate();
                }
            }
            Action::Kill => {
                if let Some(kernel) = kernel.as_ref() {
                    kernel.kill();
                }
            }
        }
    }
}

/// The host's loop (see the crate documentation).
pub async fn serve(
    options: &HostOptions,
    mut shutdown: mpsc::UnboundedReceiver<()>,
) -> Result<(), HostError> {
    let kernel_session = options.kernel_session;
    let endpoint = HostEndpoint::new(kernel_session);
    let mut listener = Listener::bind_host(&endpoint).map_err(HostError::Endpoint)?;
    registry::register(&options.registry_dir, &Registration::of_this_process(kernel_session))?;
    let _registered = Registered { dir: options.registry_dir.clone(), kernel_session };
    tracing::info!(%kernel_session, channel = %options.channel, %endpoint, "session host listening");

    let mut engine: Engine<Screen> = Engine::new(kernel_session, VERSION);
    let (output_tx, mut output_rx) = mpsc::channel::<Output>(OUTPUT_CHUNKS);
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<Event>();
    let mut kernel: Option<Kernel> = None;
    let mut pending: Option<(Vec<u8>, usize)> = None;
    let mut incoming: Option<mpsc::Receiver<(u64, Incoming)>> = None;
    let mut outgoing: Option<Outgoing> = None;
    let mut epoch = 0u64;
    let mut stopping = false;
    let mut exited = false;

    loop {
        // Output taken now may produce replies and lines; actions run right after it.
        if let Some((bytes, offset)) = pending.as_mut() {
            while *offset < bytes.len() && engine.wants_pty_output() {
                *offset += engine.pty_output(&bytes[*offset..], now());
            }
            if *offset == bytes.len() {
                pending = None;
            }
        }
        act(&mut engine, &mut kernel, kernel_session, &output_tx, &event_tx);
        engine.tick(now());
        if let Some(outgoing) = &outgoing {
            while engine.has_message() {
                let Ok(permit) = outgoing.sender.try_reserve() else { break };
                if let Some(message) = engine.poll_message() {
                    permit.send(message);
                }
            }
        }
        if engine.is_done() || (stopping && (exited || kernel.is_none())) {
            break;
        }
        let deadline = engine.next_deadline();
        let take_output = pending.is_none() && engine.wants_pty_output();
        let can_send = outgoing.is_some() && engine.has_message();
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(connection) => {
                    epoch += 1;
                    tracing::info!(peer_pid = ?connection.peer_pid(), "a daemon connected");
                    let (receiver, sender) = start_link(connection, epoch);
                    incoming = Some(receiver);
                    outgoing = Some(sender);
                    engine.connected();
                }
                Err(error) => tracing::warn!(%error, "accepting a connection failed"),
            },
            received = receive(&mut incoming) => match received {
                Some((from, Incoming::Message(message, len))) if from == epoch => {
                    if let Err(error) = engine.receive(message, len, now()) {
                        tracing::warn!(%error, "the daemon broke the protocol; disconnecting");
                        (incoming, outgoing) = (None, None);
                        engine.disconnected();
                    }
                }
                Some((from, Incoming::Closed)) if from == epoch => {
                    tracing::info!("the daemon disconnected");
                    (incoming, outgoing) = (None, None);
                    engine.disconnected();
                }
                Some(_) => {}
                None => {
                    (incoming, outgoing) = (None, None);
                    engine.disconnected();
                }
            },
            permit = reserve(outgoing.as_ref().map(|link| link.sender.clone())), if can_send => {
                if let (Some(permit), Some(message)) = (permit, engine.poll_message()) {
                    permit.send(message);
                }
            },
            chunk = output_rx.recv(), if take_output => match chunk {
                Some(Output::Bytes(bytes)) => pending = Some((bytes, 0)),
                Some(Output::End) | None => engine.pty_closed(now()),
            },
            Some(event) = event_rx.recv() => match event {
                Event::Written(credit) => engine.written(credit),
                Event::Exited(exit) => {
                    tracing::info!(?exit, "the kernel exited");
                    exited = true;
                    engine.kernel_exited(exit, now());
                    // Ends the output stream of an exited kernel (Windows: closes the
                    // pseudoconsole; POSIX: hangs up what is left of its process group).
                    if let Some(kernel) = kernel.as_ref() {
                        kernel.terminate();
                    }
                }
            },
            () = sleep_until(deadline) => {},
            Some(()) = shutdown.recv(), if !stopping => {
                tracing::info!("asked to stop; ending the kernel");
                stopping = true;
                if let Some(kernel) = kernel.as_ref() {
                    kernel.kill();
                }
            },
        }
    }
    tracing::info!(done = engine.is_done(), "session host exiting");
    drop((incoming, outgoing, listener, kernel));
    Ok(())
}

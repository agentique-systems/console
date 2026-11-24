//! The task that serves one kernel session's session host (spec §6.3, §6.4 "Kernel manager:
//! starts, supervises, reconnects to, and ends session hosts", §6.8).
//!
//! One task per kernel session that has (or is to have) a host. It
//!
//! 1. starts the host detached (`spawn_host`, spec §6.3) unless it reconnects to a host that
//!    runs already (a daemon restart, spec §10.4), and connects to its endpoint;
//! 2. resumes from what the store holds (`Link::resume`) and tells the notebook, which answers
//!    with `launch`, the end of the session, or nothing;
//! 3. tells the host the daemon's verdict on its OSC 52 writes (host 1.2), then hands every
//!    reliable host message to the notebook (with a place in the store's queue reserved
//!    first), relays live screens and clipboard writes to the serving layer, carries out the
//!    notebook's and the serving layer's requests in order (commands, output credit,
//!    acknowledgements, input, clipboard verdicts), and calls the notebook's timer (flushes,
//!    escalation);
//! 4. ends when the host closes the connection after the end of its session, which is the
//!    normal end once that end is acknowledged (`docs/protocols/host.md` "End of a session").
//!
//! A connection that ends before that is flushed (everything handled is made durable, so the
//! host resends exactly the rest), then reconnected ([`reconnect`]). A host whose endpoint is
//! not served for a whole [`RECONNECT_WINDOW`] is lost (spec §6.8 "Session host crash: that
//! kernel session is Lost"): a running host serves its endpoint all the time, so it crashed. A
//! connection that fails otherwise (the endpoint is busy, the handshake failed) is tried again
//! with a growing backoff while the host stays registered, for at most [`RECONNECT_LIMIT`].
//! Nothing here ends a process: the host ends its own kernel on `terminate` and `kill`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use console_domain::ids::{KernelSessionId, RunId};
use console_domain::input::InputEvent;
use console_platform::spawn::SpawnError;
use console_protocol::Channel;
use console_protocol::host::{
    CompletionQuery, CompletionReply, LinkQuery, MAX_PATH_QUESTIONS, PathQuery, Resolution,
};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use super::connection::{
    ConnectionError, HostCommandLine, HostConnection, connect_when_listening, spawn_host,
};
use super::link::{DaemonIdentity, FromHost, LinkError};
use crate::hub::{SharedHub, lock};
use crate::notebook::{HostFailure, HostRequest, PathQuestion, PathResolution};
use crate::serving::InputTicket;

/// How long a host that was just started may take to listen *(tunable)*. A fresh Windows
/// builder took up to a second to start a host and its kernel (ADR-104); the margin covers a
/// busy machine.
pub const START_WINDOW: Duration = Duration::from_secs(20);

/// How long a host whose connection broke may leave its endpoint unserved before its session
/// is lost *(tunable)*: a host serves its endpoint from before it registers until after its
/// session ended (`crate::hosts::discover`), so one that does not for this long crashed.
pub const RECONNECT_WINDOW: Duration = Duration::from_secs(2);

/// How long connections to a registered host that serves its endpoint may keep failing for
/// other reasons before its session is lost *(tunable)*.
pub const RECONNECT_LIMIT: Duration = Duration::from_secs(120);

/// The longest pause between two attempts to reconnect *(tunable)*.
const RECONNECT_BACKOFF: Duration = Duration::from_secs(5);

/// Logged at `info` on every (re)connection to a session host, with the kernel session
/// (`kernel_session=`) and the host protocol version both speak (`protocol=`).
pub const CONNECTED: &str = "connected to the session host";

/// What the daemon's host tasks share: who the daemon is and how hosts are started.
#[derive(Debug, Clone)]
pub struct HostContext {
    /// The daemon as it introduces itself to its hosts.
    pub identity: DaemonIdentity,
    /// The `console-host` executable.
    pub program: PathBuf,
    /// The release channel.
    pub channel: Channel,
    /// Where hosts register (`console_platform::registry::registry_dir`).
    pub registry_dir: PathBuf,
    /// Where each host's standard error goes: `<dir>/<kernel session>.log`.
    pub log_dir: PathBuf,
}

/// How a host task finds its host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// Start a new host, then connect.
    Spawn,
    /// Connect to a host that runs already (a daemon restart, spec §10.4).
    Reconnect,
}

/// Runs the host task of `kernel` until its host connection is over. `requests` are the
/// notebook's requests for this host, in order.
pub async fn run(
    hub: SharedHub,
    context: Arc<HostContext>,
    kernel: KernelSessionId,
    start: Start,
    mut requests: mpsc::UnboundedReceiver<HostRequest>,
) {
    let mut connection = match open(&hub, &context, kernel, start).await {
        Ok(connection) => Some(connection),
        Err(None) => None,
        Err(Some(failure)) => {
            fail(&hub, kernel, failure).await;
            None
        }
    };
    while let Some(conn) = connection.take() {
        match serve(&hub, kernel, conn, &mut requests).await {
            Ended::Normally => {
                lock(&hub).host_closed(kernel);
                break;
            }
            Ended::DaemonStopping => break,
            Ended::Broken(error) => {
                tracing::warn!(kernel_session = %kernel, %error, "the host connection broke");
                if !flushed(&hub, kernel).await {
                    break;
                }
                // Requests for the broken connection are void: the notebook plans anew from
                // the host's status (a run handed over and lost with the connection is handed
                // over again, `Notebook::host_connected`).
                while requests.try_recv().is_ok() {}
                match reconnect(&hub, &context, kernel).await {
                    Ok(conn) => connection = Some(conn),
                    Err(None) => {}
                    Err(Some(failure)) => fail(&hub, kernel, failure).await,
                }
            }
        }
    }
    lock(&hub).host_task_ended(kernel);
}

/// Starts the host if asked to, and connects to it. `Err(None)`: the daemon is stopping.
async fn open(
    hub: &SharedHub,
    context: &HostContext,
    kernel: KernelSessionId,
    start: Start,
) -> Result<HostConnection, Option<HostFailure>> {
    if start == Start::Reconnect {
        return reconnect(hub, context, kernel).await;
    }
    {
        // Logs of live sessions and of hosts with a task are written to: left alone.
        let live: HashSet<KernelSessionId> = {
            let hub = lock(hub);
            let mut live: HashSet<KernelSessionId> = hub
                .core()
                .map(|core| core.notebook().live_kernel_ids().into_iter().collect())
                .unwrap_or_default();
            live.extend(hub.host_tasks());
            live
        };
        let dir = context.log_dir.clone();
        let _ = tokio::task::spawn_blocking(move || {
            super::logs::prune(&dir, &live, super::logs::Limits::DEFAULT)
        })
        .await;
    }
    let command = HostCommandLine {
        program: context.program.clone(),
        channel: context.channel.clone(),
        kernel_session: kernel,
        registry_dir: Some(context.registry_dir.clone()),
        log_file: context.log_dir.join(format!("{kernel}.log")),
    };
    if let Err(error) = console_platform::fs::create_private_dir_all(&context.log_dir) {
        tracing::warn!(kernel_session = %kernel, %error, "no directory for host logs");
        return Err(Some(HostFailure::NotStarted));
    }
    let spawned = tokio::task::spawn_blocking(move || spawn_host(&command)).await;
    match spawned {
        Ok(Ok(spawned)) => {
            tracing::info!(kernel_session = %kernel, pid = spawned.pid, "session host started");
        }
        Ok(Err(error @ SpawnError::BreakawayRefused { .. })) => {
            tracing::warn!(
                kernel_session = %kernel,
                %error,
                "the session host cannot be started detached from this daemon's job"
            );
            return Err(Some(HostFailure::NotStarted));
        }
        Ok(Err(error)) => {
            tracing::warn!(kernel_session = %kernel, %error, "the session host could not start");
            return Err(Some(HostFailure::NotStarted));
        }
        Err(error) => {
            tracing::warn!(kernel_session = %kernel, %error, "starting the session host failed");
            return Err(Some(HostFailure::NotStarted));
        }
    }
    connect_when_listening(kernel, &context.identity, START_WINDOW).await.map_err(|error| {
        tracing::warn!(kernel_session = %kernel, %error, "no connection to the session host");
        Some(HostFailure::NotStarted)
    })
}

/// Connects again to a host that runs already (see the module documentation). `Err(None)`:
/// the daemon is stopping; `Err(Some(Lost))`: the host is gone.
async fn reconnect(
    hub: &SharedHub,
    context: &HostContext,
    kernel: KernelSessionId,
) -> Result<HostConnection, Option<HostFailure>> {
    let registration = console_platform::registry::registration_path(&context.registry_dir, kernel);
    let give_up = Instant::now() + RECONNECT_LIMIT;
    let mut pause = Duration::from_millis(250);
    loop {
        let error = match connect_when_listening(kernel, &context.identity, RECONNECT_WINDOW).await
        {
            Ok(conn) => return Ok(conn),
            Err(error) => error,
        };
        // One look at a local file: not worth a blocking task.
        let registered = registration.try_exists().unwrap_or(false);
        // Not served for a whole window: crashed. Anything else is tried again.
        let unserved = matches!(error, ConnectionError::Timeout(_));
        if unserved || !registered || Instant::now() >= give_up {
            tracing::warn!(kernel_session = %kernel, %error, registered, "the host is gone");
            return Err(Some(HostFailure::Lost));
        }
        tracing::info!(kernel_session = %kernel, %error, ?pause, "no connection to the host; trying again");
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(RECONNECT_BACKOFF);
        let stopping = {
            let hub = lock(hub);
            hub.stop_reason().is_some() || hub.store().is_none()
        };
        if stopping {
            return Err(None);
        }
    }
}

/// Records a failure of the host in the notebook.
async fn fail(hub: &SharedHub, kernel: KernelSessionId, failure: HostFailure) {
    let Some(store) = lock(hub).store() else { return };
    let Ok(permit) = store.reserve().await else { return };
    lock(hub).host_failed(kernel, failure, permit);
}

/// Makes everything handled so far durable and waits for it. `false` when the daemon is
/// stopping.
async fn flushed(hub: &SharedHub, kernel: KernelSessionId) -> bool {
    let Some(store) = lock(hub).store() else { return false };
    let Ok(permit) = store.reserve().await else { return false };
    let (done, durable) = oneshot::channel();
    lock(hub).host_disconnected(kernel, done, permit);
    durable.await.is_ok()
}

/// How a connection ended.
enum Ended {
    /// The host closed it after the end of its session was acknowledged.
    Normally,
    /// The daemon is stopping (the store or the notebook is gone).
    DaemonStopping,
    /// It broke before that.
    Broken(String),
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// What one connection keeps besides the link: input that waits for the host's credit, and
/// the completions asked of the kernel and not answered yet.
#[derive(Default)]
struct Pending {
    /// Input events in their order, each sent once the host's input window has room for it.
    /// Bounded by the session's input gate (`crate::serving::InputGate`).
    input: VecDeque<(RunId, u64, InputEvent, Option<InputTicket>)>,
    /// Who waits for the answer to each `complete`, by its `req`. An answer nobody waits for
    /// any more (the asker's deadline passed) is dropped.
    completions: HashMap<u64, oneshot::Sender<CompletionReply>>,
    /// Who waits for the answer to each path or link question (host 1.3), by its `req`: at
    /// most [`MAX_PATH_QUESTIONS`] outstanding, answered or not by their askers' deadline.
    paths: HashMap<u64, oneshot::Sender<Option<PathResolution>>>,
    next_req: u64,
}

impl Pending {
    /// Sends the waiting input that fits the host's window, in order.
    async fn send_input(&mut self, conn: &mut HostConnection) -> Result<(), ConnectionError> {
        while let Some((run, seq, event, ticket)) = self.input.pop_front() {
            match conn.input_with_seq(run, seq, event.clone()).await {
                Ok(()) => drop(ticket),
                Err(ConnectionError::Link(LinkError::NoCredit)) => {
                    self.input.push_front((run, seq, event, ticket));
                    return Ok(());
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

/// Serves one connection (see the module documentation).
async fn serve(
    hub: &SharedHub,
    kernel: KernelSessionId,
    mut conn: HostConnection,
    requests: &mut mpsc::UnboundedReceiver<HostRequest>,
) -> Ended {
    let Some(store) = lock(hub).store() else { return Ended::DaemonStopping };
    let stored = lock(hub).stored_seq(kernel);
    if let Err(error) = conn.resume(stored).await {
        return Ended::Broken(error.to_string());
    }
    // Every connection of 1.2 hears the verdict before the host reports a write (host.md
    // "Clipboard (1.2)"); a change after this read reaches this task as a request.
    let verdict = lock(hub).clipboard_host_verdict(kernel);
    if let Err(error) = conn.clipboard_verdict(verdict).await {
        return Ended::Broken(error.to_string());
    }
    let status = *conn.status();
    // `negotiated` is known once the handshake is done, which `connect` waits for. A host of
    // the build before speaks an earlier version (spec §6.8).
    let negotiated = conn.link().negotiated().unwrap_or(console_protocol::host::V1_0);
    {
        let Ok(permit) = store.reserve().await else { return Ended::DaemonStopping };
        lock(hub).host_connected(kernel, &status, negotiated, permit);
    }
    tracing::info!(
        kernel_session = %kernel,
        protocol = %negotiated,
        resumed_from = stored,
        next = status.next_seq,
        "{CONNECTED}"
    );
    let mut pending = Pending::default();
    loop {
        let deadline = lock(hub).host_deadline(kernel);
        tokio::select! {
            message = conn.next() => match message {
                Ok(Some(FromHost::Event { seq, event, credit })) => {
                    let Ok(permit) = store.reserve().await else { return Ended::DaemonStopping };
                    lock(hub).host_event(kernel, seq, event, credit, permit);
                    // On one thread, one message at a time: a flooding host's next message
                    // waits behind the daemon's other work (another session's keystroke and its
                    // echo, spec §1.5 M-08), instead of up to a runtime budget of its messages
                    // running first. With workers, back to back: a client's request runs on the
                    // other worker meanwhile, and the runtime's budget makes this task yield
                    // after a batch, so every host is served in turn (spec §6.5, ADR-118).
                    if crate::RUNTIME_WORKERS == 1 {
                        tokio::task::yield_now().await;
                    }
                }
                Ok(Some(FromHost::Screen(update))) => lock(hub).host_screen(kernel, update),
                Ok(Some(FromHost::InputCredit(_))) => {
                    if let Err(error) = pending.send_input(&mut conn).await {
                        return Ended::Broken(error.to_string());
                    }
                }
                Ok(Some(FromHost::Completions(reply))) => {
                    if let Some(asker) = pending.completions.remove(&reply.req) {
                        let _ = asker.send(reply);
                    }
                }
                Ok(Some(FromHost::PathAnswer(answer))) => {
                    if let Some(asker) = pending.paths.remove(&answer.req) {
                        let _ = asker.send(Some(PathResolution::Path(answer.resolution)));
                    }
                }
                Ok(Some(FromHost::LinkAnswer(answer))) => {
                    if let Some(asker) = pending.paths.remove(&answer.req) {
                        let _ = asker.send(Some(PathResolution::Link(answer.resolution)));
                    }
                }
                Ok(Some(FromHost::Clipboard(write))) => lock(hub).host_clipboard(kernel, write),
                Ok(Some(FromHost::Crop { seq, receipt, credit })) => {
                    let Ok(permit) = store.reserve().await else { return Ended::DaemonStopping };
                    lock(hub).host_crop(kernel, seq, receipt, credit, permit);
                }
                Ok(Some(FromHost::Status(_))) => {
                    return Ended::Broken("a second status on one connection".into());
                }
                // The normal end only once the end of the session is acknowledged; a host that
                // closes before that (it ended a session that never launched a kernel, or it
                // went away) is looked for again.
                Ok(None) if conn.link().session_acknowledged() => return Ended::Normally,
                Ok(None) => return Ended::Broken("the host closed the connection".into()),
                Err(error) => return Ended::Broken(error.to_string()),
            },
            request = requests.recv() => {
                let Some(request) = request else { return Ended::DaemonStopping };
                if let Err(error) = carry_out(&mut conn, request, &mut pending).await {
                    return Ended::Broken(error.to_string());
                }
            }
            () = sleep_until(deadline) => {
                let Ok(permit) = store.reserve().await else { return Ended::DaemonStopping };
                lock(hub).host_tick(kernel, permit);
            }
        }
    }
}

/// Carries out one of the notebook's or the serving layer's requests on the connection.
async fn carry_out(
    conn: &mut HostConnection,
    request: HostRequest,
    pending: &mut Pending,
) -> Result<(), ConnectionError> {
    match request {
        HostRequest::Command(command) => conn.send(&command).await,
        HostRequest::Durable { seq, credit } => {
            if seq > 0 && seq > conn.link().acked() {
                conn.ack(seq).await?;
            }
            if credit > 0 {
                conn.consumed(credit).await?;
            }
            Ok(())
        }
        HostRequest::Credit { credit } => {
            if credit > 0 {
                conn.consumed(credit).await?;
            }
            Ok(())
        }
        HostRequest::Input { run, seq, event, ticket } => {
            pending.input.push_back((run, seq, event, ticket));
            pending.send_input(conn).await
        }
        HostRequest::Complete { text, reply } => {
            if !conn.link().completes() {
                // A host of protocol 1.0 has no `complete` (host.md "Versions").
                let _ = reply.send(CompletionReply::unavailable(1));
                return Ok(());
            }
            pending.next_req += 1;
            let req = pending.next_req;
            conn.complete(&CompletionQuery { req, text }).await?;
            pending.completions.insert(req, reply);
            Ok(())
        }
        HostRequest::Clipboard(verdict) => conn.clipboard_verdict(verdict).await,
        HostRequest::Path { question, reply } => {
            if !conn.link().asks_paths() {
                let unavailable = match question {
                    PathQuestion::Translate { .. } => PathResolution::Path(Resolution::Unavailable),
                    PathQuestion::Resolve(_) => PathResolution::Link(Resolution::Unavailable),
                };
                let _ = reply.send(Some(unavailable));
                return Ok(());
            }
            // Bounded, so that no client can make a distribution start `wslpath` without
            // bound (host.md "Paths and links (1.3)").
            if pending.paths.len() >= MAX_PATH_QUESTIONS {
                let _ = reply.send(None);
                return Ok(());
            }
            pending.next_req += 1;
            let req = pending.next_req;
            match question {
                PathQuestion::Translate { path, to } => {
                    conn.translate_path(&PathQuery { req, path, to }).await?;
                }
                PathQuestion::Resolve(uri) => conn.resolve_link(&LinkQuery { req, uri }).await?,
            }
            pending.paths.insert(req, reply);
            Ok(())
        }
    }
}

//! Notebooks through a real daemon and real session hosts (spec §3.6, §3.10, §6.6, §10.4):
//! a store seeded before the daemon starts, requests through `console-client`, the kernel
//! sessions the daemon reports, the store read back after the daemon has stopped, and a guard
//! that ends every session host a scenario leaves behind.
//!
//! # Who stops what
//!
//! Session hosts are started by the daemon, detached (spec §6.3): they are not children of the
//! test. A scenario ends its kernels through the daemon (`end_kernel`, `stop_daemon { force }`).
//! When it fails before that, [`HostsGuard`] ends what is still registered the way a daemon
//! does, through each host's own endpoint: it connects as a daemon of the channel, sends `kill`
//! (or `terminate` to a host whose kernel never started), and acknowledges until the host has
//! exited. Nothing is ended by process ID or by name.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail, ensure};
use console_client::{Client, ClientError};
use console_domain::document::Document;
use console_domain::env::ExecEnv;
use console_domain::ids::{DocumentId, KernelSessionId, ProfileId, SurfaceId, ViewId, WorkspaceId};
use console_domain::kernel::{KernelLevel, KernelSessionInfo, KernelState, LaunchSpec, Profile};
use console_domain::workspace::{LayoutNode, Pane, Surface, View, Workspace};
use console_platform::dirs::Dirs;
use console_protocol::Channel;
use console_protocol::client::pb;
use console_protocol::common::{ErrorCode, WireId, pb as common_pb};
use console_store::Store;
use consoled::hosts::{DaemonIdentity, FromHost};

use crate::harness::{DaemonHarness, STEP, helper_program};

/// A request: one arm of `ClientMessage.body`.
pub type Request = pb::client_message::Body;
/// An answer: one arm of `ServerMessage.body`.
pub type Answer = pb::server_message::Body;

/// Set (to any value) where session hosts must start detached: `remote run --direct-nextest`
/// sets it. A scenario whose host could not be started detached fails then instead of
/// printing `SKIP`.
pub const REQUIRE_DETACHMENT: &str = "CONSOLE_REQUIRE_DETACHMENT";

/// The store directory of a harness's daemon.
#[must_use]
pub fn store_root(harness: &DaemonHarness) -> PathBuf {
    consoled::store_root(&Dirs::under_root(harness.data_dir(), harness.channel()).data)
}

/// The directory a harness's daemon's session hosts register in.
#[must_use]
pub fn registry_dir(harness: &DaemonHarness) -> PathBuf {
    let dirs = Dirs::under_root(harness.data_dir(), harness.channel());
    console_platform::registry::registry_dir(&dirs, harness.channel())
}

/// The log of the session host of `kernel` (`consoled`: `<logs>/hosts/<kernel session>.log`),
/// empty when there is none.
#[must_use]
pub fn host_log(harness: &DaemonHarness, kernel: KernelSessionId) -> String {
    let dirs = Dirs::under_root(harness.data_dir(), harness.channel());
    std::fs::read_to_string(dirs.logs.join("hosts").join(format!("{kernel}.log")))
        .unwrap_or_default()
}

/// A Raw-level launch of the helper executable playing a kernel (`it-client kernel ...`).
pub fn raw_kernel(args: &[&str]) -> anyhow::Result<LaunchSpec> {
    let program = helper_program()?;
    let mut all = vec!["kernel".to_owned()];
    all.extend(args.iter().map(|arg| (*arg).to_owned()));
    Ok(LaunchSpec {
        env: ExecEnv::Host,
        program: program.to_string_lossy().into_owned(),
        args: all,
        cwd: None,
        env_overrides: Vec::new(),
        level: KernelLevel::Raw,
    })
}

/// What [`seed`] stored.
#[derive(Debug, Clone)]
pub struct Seeded {
    /// The profile.
    pub profile: ProfileId,
    /// The workspace.
    pub workspace: WorkspaceId,
    /// Its view.
    pub view: ViewId,
    /// The surface its one pane shows.
    pub surface: SurfaceId,
    /// The surface's document.
    pub document: DocumentId,
}

/// Seeds the store of a harness whose daemon does not run yet: a profile with `launch`, and a
/// workspace whose one view shows a surface of that profile, with no kernel. The daemon that
/// starts next loads it (spec §10.4).
pub fn seed(harness: &DaemonHarness, launch: LaunchSpec) -> anyhow::Result<Seeded> {
    seed_store(&store_root(harness), launch)
}

/// [`seed`] for the store at `root` (a daemon of any channel and data directory that does not
/// run yet: the desktop scenarios start the real window against one).
pub fn seed_store(root: &Path, launch: LaunchSpec) -> anyhow::Result<Seeded> {
    let mut store = Store::open(root).context("open the store to seed it")?;
    let profile = Profile { id: ProfileId::new(), name: "Test kernel".into(), launch };
    let surface = Surface::new(SurfaceId::new(), "Test".into(), DocumentId::new(), profile.id)?;
    let workspace = Workspace::new(WorkspaceId::new(), "Tests".into(), Vec::new())?;
    let view = View::new(
        ViewId::new(),
        workspace.id,
        "Main".into(),
        Some(LayoutNode::single(Pane::new(surface.id))),
    )?;
    let mut txn = store.begin()?;
    txn.put_profile(&profile)?;
    txn.insert_surface(&surface)?;
    txn.insert_workspace(&workspace)?;
    txn.insert_view(&view)?;
    txn.commit()?;
    Ok(Seeded {
        profile: profile.id,
        workspace: workspace.id,
        view: view.id,
        surface: surface.id,
        document: surface.document,
    })
}

/// Sends a request and returns its answer; an error answer is an error.
pub fn call(client: &Client, body: Request) -> anyhow::Result<Answer> {
    client.request(body).map_err(|error| anyhow!("the request failed: {error}"))
}

/// Sends a request that must be refused, and returns the error code.
pub fn refused(client: &Client, body: Request) -> anyhow::Result<ErrorCode> {
    match client.request(body) {
        Err(ClientError::Remote(error)) => Ok(error.code),
        other => bail!("expected a refusal, got {other:?}"),
    }
}

/// `start_kernel` for `surface` at 80 × 24.
pub fn start_kernel(client: &Client, surface: SurfaceId) -> anyhow::Result<KernelSessionInfo> {
    let body = Request::StartKernel(pb::StartKernel {
        surface: surface.to_wire(),
        size: Some(common_pb::TerminalSize { cols: 80, rows: 24 }),
        cwd: None,
    });
    match call(client, body)? {
        Answer::KernelSession(info) => Ok(info.try_into()?),
        other => bail!("expected a kernel session, got {other:?}"),
    }
}

/// Every kernel session the daemon holds.
pub fn kernel_sessions(client: &Client) -> anyhow::Result<Vec<KernelSessionInfo>> {
    let mut all = Vec::new();
    let mut after = Vec::new();
    loop {
        let body = Request::ListKernelSessions(pb::ListKernelSessions { after, limit: 0 });
        let Answer::KernelSessions(page) = call(client, body)? else {
            bail!("expected kernel sessions");
        };
        for info in page.kernel_sessions {
            all.push(KernelSessionInfo::try_from(info)?);
        }
        if !page.more {
            return Ok(all);
        }
        after = all.last().map(|info| info.id.to_wire()).unwrap_or_default();
    }
}

/// Waits until kernel session `id` is in a state `done` accepts, and returns its record.
pub fn wait_kernel(
    client: &Client,
    id: KernelSessionId,
    what: &str,
    done: impl Fn(KernelState) -> bool,
) -> anyhow::Result<KernelSessionInfo> {
    let deadline = Instant::now() + STEP;
    loop {
        let info = kernel_sessions(client)?.into_iter().find(|info| info.id == id);
        if let Some(info) = info {
            if done(info.state) {
                return Ok(info);
            }
            ensure!(
                Instant::now() < deadline,
                "kernel session {id} is {:?}, not {what}",
                info.state
            );
        } else {
            ensure!(Instant::now() < deadline, "kernel session {id} is not listed");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// What the daemon logs when Windows refuses to start a session host outside the daemon's job
/// (`consoled::hosts::supervisor`).
const BREAKAWAY_REFUSED: &str = "cannot be started detached from this daemon's job";

/// Whether the session host of a kernel could not be started detached because a job of this
/// test process forbids breakaway (Windows, inside cargo's job): prints a visible SKIP, or fails
/// where [`REQUIRE_DETACHMENT`] is set. `Ok(true)`: the scenario cannot go on. A host that
/// failed for any other reason (a missing `console-host`, say) fails the scenario.
pub fn host_refused(
    harness: &DaemonHarness,
    info: &KernelSessionInfo,
    scenario: &str,
) -> anyhow::Result<bool> {
    use console_domain::kernel::FailureReason;
    match info.state {
        KernelState::Failed(FailureReason::HostUnavailable) => {}
        KernelState::Failed(reason) => bail!("{scenario}: the kernel failed: {reason:?}"),
        _ => return Ok(false),
    }
    let refused = cfg!(windows)
        && crate::harness::wait_until(Duration::from_secs(5), || {
            harness.log().contains(BREAKAWAY_REFUSED)
        });
    ensure!(refused, "{scenario}: the session host could not be started");
    ensure!(
        std::env::var_os(REQUIRE_DETACHMENT).is_none(),
        "{scenario}: the session host could not be started, and {REQUIRE_DETACHMENT} is set"
    );
    println!(
        "SKIP: {scenario}: the session host could not be started detached (inside a job that \
         forbids breakaway; run it with `remote run --direct-nextest`)"
    );
    Ok(true)
}

/// The document of `document` as the store holds it after the daemon stopped.
pub fn stored_document(harness: &DaemonHarness, document: DocumentId) -> anyhow::Result<Document> {
    let store = Store::open(&store_root(harness)).context("open the store after the daemon")?;
    Ok(store.document(document)?)
}

/// The text of the lines of `source` as the store holds them after the daemon stopped.
pub fn stored_lines(
    harness: &DaemonHarness,
    source: console_domain::output::OutputSource,
) -> anyhow::Result<Vec<String>> {
    let store = Store::open(&store_root(harness)).context("open the store after the daemon")?;
    let range = store.read_lines(source, 0..u64::MAX)?;
    Ok(range.lines.iter().map(|line| line.text.text().to_owned()).collect())
}

/// Ends, on drop, every session host still registered for a harness's channel (see the module
/// documentation). Declare it after the harness, so that it runs before the harness's
/// directories are removed.
#[derive(Debug)]
pub struct HostsGuard {
    channel: Channel,
    registry: PathBuf,
}

impl HostsGuard {
    /// A guard for the hosts of `harness`.
    #[must_use]
    pub fn new(harness: &DaemonHarness) -> Self {
        Self { channel: harness.channel().clone(), registry: registry_dir(harness) }
    }

    /// Ends every registered host now; returns how many were found.
    pub fn end_all(&self) -> usize {
        end_registered(&self.channel, &self.registry)
    }
}

impl Drop for HostsGuard {
    fn drop(&mut self) {
        let ended = self.end_all();
        if ended > 0 {
            eprintln!("cleanup: ended {ended} session host(s) a scenario left behind");
        }
    }
}

/// Ends every host registered in `registry` through its endpoint; returns how many were found.
fn end_registered(channel: &Channel, registry: &Path) -> usize {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
        return 0;
    };
    runtime.block_on(async {
        let found = consoled::hosts::discover(registry).await.map(|d| d.found).unwrap_or_default();
        let identity = DaemonIdentity::new("it-cleanup", channel.clone());
        for registration in &found {
            let ended =
                tokio::time::timeout(STEP, end_host(registration.kernel_session, &identity));
            if let Ok(Err(error)) | Err(error) = ended.await.map_err(|_| anyhow!("timed out")) {
                eprintln!(
                    "cleanup: the host of {} did not end: {error:#}",
                    registration.kernel_session
                );
            }
        }
        found.len()
    })
}

async fn end_host(kernel: KernelSessionId, identity: &DaemonIdentity) -> anyhow::Result<()> {
    use console_protocol::host::HostCommand;
    let mut conn = match consoled::hosts::connect(kernel, identity).await {
        Ok(conn) => conn,
        Err(consoled::hosts::ConnectionError::Ipc(console_platform::ipc::IpcError::NotRunning)) => {
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    // Everything the host sent counts as taken: nobody stores it here, and a host that dropped
    // what an earlier daemon acknowledged refuses to be resumed below that.
    let sent = conn.status().next_seq - 1;
    conn.resume(sent).await?;
    let command = if conn.status().launched { HostCommand::Kill } else { HostCommand::Terminate };
    conn.send(&command).await?;
    loop {
        match conn.next().await {
            Ok(Some(FromHost::Event { seq, credit, .. })) => {
                conn.ack(seq).await?;
                conn.consumed(credit).await?;
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => return Ok(()),
        }
    }
}

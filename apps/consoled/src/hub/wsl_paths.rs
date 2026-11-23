//! Path and link questions about WSL2 distributions (spec §13.4, F-039; client.md "Paths and
//! links"): translation runs inside the distribution, never by rewriting strings. The daemon asks
//! a live kernel session of the distribution, whose session host asks its agent (`wslpath`
//! rules; host.md "Paths and links (1.3)"), and answers the client within [`ANSWER_WAIT`].
//! Questions about host paths and host kernels' links are the notebook's
//! (`crate::notebook::requests`): this module answers `None` for them.
//!
//! * `translate_path` to or from a distribution, or between two through the Windows form, asks a
//!   kernel session of that distribution that runs through its agent (not in fallback mode)
//!   and whose host is connected: `NOT_FOUND` when there is none, `UNSUPPORTED` when the path
//!   has no form there, `BUSY` when the agent did not answer in time or 16 questions are
//!   outstanding on that host.
//! * `resolve_link` of a WSL2 kernel session asks that session's host; the answer is checked to
//!   be a local file of this machine, in the session's own distribution
//!   (`ResolvedLink::check_for`), before it is sent.

use std::time::Duration;

use console_domain::env::{EnvPath, ExecEnv};
use console_domain::ids::KernelSessionId;
use console_domain::limits::MAX_PATH_BYTES;
use console_protocol::client::{self, ResolvedLink, pb};
use console_protocol::common::{ErrorCode, RemoteError, pb as common_pb};
use console_protocol::host::Resolution;
use tokio::sync::{mpsc, oneshot};

use super::{ConnId, Hub, Outcome, message};
use crate::notebook::kernels::HostPhase;
use crate::notebook::{HostRequest, PathQuestion, PathResolution, Plan};
use crate::ops::Answer;
use crate::outlet::ReplySlot;

/// How long the daemon waits for a session host's answer *(tunable)*: host.md "Paths and links
/// (1.3)", 2 s; a later answer is dropped by its `req`.
pub const ANSWER_WAIT: Duration = Duration::from_secs(2);

/// What a path or link answer takes on the client's queue at most: two paths and the frame.
const PATH_REPLY_BYTES: usize = 2 * MAX_PATH_BYTES + 1024;

fn refused(error: RemoteError) -> Outcome {
    Outcome::Now(Answer::Error(error.into()), super::Next::Continue)
}

fn malformed(error: impl std::fmt::Display) -> RemoteError {
    RemoteError::new(ErrorCode::Unsupported, error.to_string())
}

fn no_translator() -> RemoteError {
    RemoteError::new(
        ErrorCode::NotFound,
        "no live kernel session of the distribution that can translate",
    )
}

fn busy() -> RemoteError {
    RemoteError::new(ErrorCode::Busy, "the distribution did not answer in time")
}

fn no_form() -> RemoteError {
    RemoteError::new(ErrorCode::Unsupported, "the path has no form there")
}

/// A host that can answer for a distribution, and where its requests go.
type Asker = mpsc::UnboundedSender<HostRequest>;

impl Hub {
    /// The host of a live kernel session of `distro` that runs through its agent and is
    /// connected (spec §13.4: "translation runs inside the distribution"); the oldest one.
    fn translator_of(&self, distro: &str) -> Option<Asker> {
        let core = self.core.as_ref()?;
        core.notebook
            .kernel_infos()
            .filter(|info| info.state.is_live())
            .filter(|info| {
                matches!(&info.launch.env, ExecEnv::Wsl { distro: theirs } if theirs.eq_ignore_ascii_case(distro))
            })
            .filter(|info| info.wsl.as_ref().is_some_and(|wsl| wsl.fallback.is_none()))
            .filter(|info| {
                core.notebook.kernel(info.id).is_some_and(|k| k.phase() == HostPhase::Connected)
            })
            .find_map(|info| core.hosts.get(&info.id).cloned())
    }

    /// The host of kernel session `kernel` when it is a WSL2 session that runs through its
    /// agent and is connected.
    fn translator_for(&self, kernel: KernelSessionId) -> Option<Asker> {
        let core = self.core.as_ref()?;
        let found = core.notebook.kernel(kernel)?;
        let info = found.session().info();
        let through_agent = info.wsl.as_ref().is_some_and(|wsl| wsl.fallback.is_none());
        let usable = info.state.is_live() && through_agent && found.phase() == HostPhase::Connected;
        if usable { core.hosts.get(&kernel).cloned() } else { None }
    }

    /// `translate_path` to, from, or between WSL2 distributions (module documentation); `None`
    /// for a host path asked for on the host, which the notebook answers.
    pub(super) fn translate_path_in_wsl(
        &mut self,
        conn: ConnId,
        request_id: u64,
        translate: &pb::TranslatePath,
    ) -> Option<Outcome> {
        let (path, to) = match client::translate_path_query(translate) {
            Ok(query) => query,
            Err(error) => return Some(refused(malformed(error))),
        };
        let (first, second) = match (&path, &to) {
            (EnvPath::Host(_), ExecEnv::Host) => return None,
            (EnvPath::Wsl { distro, .. }, ExecEnv::Wsl { distro: wanted })
                if distro.eq_ignore_ascii_case(wanted) =>
            {
                let answer = translated(&path);
                return Some(Outcome::Now(answer, super::Next::Continue));
            }
            (EnvPath::Host(_), ExecEnv::Wsl { distro }) => (self.translator_of(distro), None),
            (EnvPath::Wsl { distro, .. }, ExecEnv::Host) => (self.translator_of(distro), None),
            // Between two distributions through the Windows form (client.md).
            (EnvPath::Wsl { distro, .. }, ExecEnv::Wsl { distro: wanted }) => {
                let second = self.translator_of(wanted);
                if second.is_none() {
                    return Some(refused(no_translator()));
                }
                (self.translator_of(distro), second)
            }
        };
        let Some(first) = first else { return Some(refused(no_translator())) };
        let reply = self.reply_slot(conn, PATH_REPLY_BYTES)?;
        tokio::spawn(answer_translation(reply, request_id, path, to, first, second));
        Some(Outcome::Read(Plan::default()))
    }

    /// `resolve_link` of a WSL2 kernel session (module documentation); `None` for a kernel on
    /// the host, which the notebook answers.
    pub(super) fn resolve_link_in_wsl(
        &mut self,
        conn: ConnId,
        request_id: u64,
        resolve: &pb::ResolveLink,
    ) -> Option<Outcome> {
        let (kernel, uri) = match client::resolve_link_query(resolve) {
            Ok(query) => query,
            Err(error) => return Some(refused(malformed(error))),
        };
        let core = self.core.as_ref()?;
        let env = core.notebook.kernel_infos().find(|info| info.id == kernel)?.launch.env;
        if env == ExecEnv::Host {
            return None;
        }
        let Some(asker) = self.translator_for(kernel) else {
            return Some(refused(RemoteError::new(
                ErrorCode::NotFound,
                "the kernel session cannot resolve links now: it has ended, or runs without its \
                 agent",
            )));
        };
        let reply = self.reply_slot(conn, PATH_REPLY_BYTES)?;
        tokio::spawn(answer_link(reply, request_id, uri, env, asker));
        Some(Outcome::Read(Plan::default()))
    }
}

/// The answer that names `path`.
fn translated(path: &EnvPath) -> Answer {
    match common_pb::EnvPath::try_from(path) {
        Ok(path) => Answer::TranslatedPath(pb::TranslatedPath { path: Some(path) }),
        Err(error) => Answer::Error(malformed(error).into()),
    }
}

/// Asks `asker` and waits at most [`ANSWER_WAIT`]: `None` when it did not answer in time, its
/// connection broke, or too many questions are outstanding.
async fn ask(asker: &Asker, question: PathQuestion) -> Option<PathResolution> {
    let (reply, answer) = oneshot::channel();
    asker.send(HostRequest::Path { question, reply }).ok()?;
    tokio::time::timeout(ANSWER_WAIT, answer).await.ok()?.ok()?
}

/// Translates through one host, or through two by way of the Windows form.
async fn answer_translation(
    reply: ReplySlot,
    request_id: u64,
    path: EnvPath,
    to: ExecEnv,
    first: Asker,
    second: Option<Asker>,
) {
    let answer = match second {
        None => translation(&first, path, to).await,
        Some(second) => match translation(&first, path, ExecEnv::Host).await {
            Ok(windows) => translation(&second, windows, to).await,
            Err(error) => Err(error),
        },
    };
    let answer = match answer {
        Ok(path) => translated(&path),
        Err(error) => Answer::Error(error.into()),
    };
    let _ = reply.reply(message(request_id, answer));
}

/// One hop: the path in `to`, checked to be absolute and in that environment.
async fn translation(asker: &Asker, path: EnvPath, to: ExecEnv) -> Result<EnvPath, RemoteError> {
    let question = PathQuestion::Translate { path, to: to.clone() };
    match ask(asker, question).await {
        Some(PathResolution::Path(Resolution::Found(found)))
            if found.exec_env() == to && found.check_absolute().is_ok() =>
        {
            Ok(found)
        }
        Some(PathResolution::Path(Resolution::Found(_) | Resolution::None)) => Err(no_form()),
        _ => Err(busy()),
    }
}

/// Resolves a link through the kernel session's host and checks the answer before it goes out.
async fn answer_link(reply: ReplySlot, request_id: u64, uri: String, env: ExecEnv, asker: Asker) {
    let answer = match ask(&asker, PathQuestion::Resolve(uri)).await {
        Some(PathResolution::Link(Resolution::Found(link))) => link_answer(&link, &env),
        Some(PathResolution::Link(Resolution::None)) => Answer::Error(
            RemoteError::new(ErrorCode::Unsupported, "the link names no file of the session")
                .into(),
        ),
        _ => Answer::Error(busy().into()),
    };
    let _ = reply.reply(message(request_id, answer));
}

/// A resolved link as the client gets it, only when it is a local file of this machine in the
/// session's own environment (spec §12.2 "Links").
fn link_answer(link: &ResolvedLink, env: &ExecEnv) -> Answer {
    let checked = link.check_for(env).and_then(|()| pb::ResolvedLink::try_from(link));
    match checked {
        Ok(wire) => Answer::ResolvedLink(wire),
        Err(error) => {
            Answer::Error(RemoteError::new(ErrorCode::Unsupported, error.to_string()).into())
        }
    }
}

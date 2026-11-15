//! Terminal sessions as a client sees them (spec §6.2, §6.3, §6.5): the session's description,
//! idempotency keys, and the typed requests.
//!
//! # Idempotency (spec §6.5 "Reliability", contract C-1.5)
//!
//! `session_create`, `session_input` and `session_terminate` change something in the daemon, so
//! each takes an [`OperationId`]. The caller makes one with [`OperationId::fresh`] per action
//! and keeps it until the request is answered. When the connection is lost first, nobody knows
//! whether the daemon carried the request out; the caller then repeats the **same call with
//! the same key** on a new connection. The daemon remembers the outcome of a keyed request
//! (at least the 1,024 most recent keys, for at least 60 seconds each) and answers a repeated
//! key with the remembered reply instead of starting a second shell or typing the input twice.

use std::fmt;

use console_domain::{
    DocumentId, EnvPath, ExitStatus, IdError, LaunchSpec, ResourceId, SessionState, SurfaceId,
};
use console_protocol::pb;
use pb::client_frame::Body as Request;
use pb::server_frame::Body as Reply;
use uuid::Uuid;

use crate::client::Client;
use crate::error::ClientError;

/// Most sessions a client takes from one `SessionListResponse` or `SessionSubscribeResponse`
/// *(tunable)*. A longer list is dropped whole and counted in
/// [`ClientStats::oversized_messages`](crate::ClientStats::oversized_messages).
pub const MAX_SESSIONS: usize = 4096;

/// The idempotency key of one mutating request: 16 bytes, a UUIDv7 (spec §6.5 "Reliability";
/// contract C-1.5).
///
/// The daemon remembers the outcome of a keyed request (at least the 1,024 most recent keys,
/// for at least 60 s each) and answers a request that repeats a key with that outcome, so a
/// retry after a lost connection never starts a second shell or types an input twice.
///
/// One key stands for one action of the user. Passing the same key again repeats *that*
/// request and nothing else: the daemon refuses a known key on another kind of request or
/// for another session with `INVALID_REQUEST`.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct OperationId([u8; 16]);

impl OperationId {
    /// A key no request has carried before.
    #[must_use]
    pub fn fresh() -> Self {
        Self(Uuid::now_v7().into_bytes())
    }

    /// A key that was made earlier with [`OperationId::fresh`] and kept as bytes.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// The 16 bytes that go into `ClientFrame.operation_id`.
    #[must_use]
    pub const fn to_bytes(self) -> [u8; 16] {
        self.0
    }
}

impl fmt::Display for OperationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&Uuid::from_bytes(self.0).as_hyphenated(), f)
    }
}

impl fmt::Debug for OperationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "OperationId({self})")
    }
}

/// An enum field as it arrived: a value this build knows, or the number a newer daemon sent.
///
/// A client never fails on a value it does not know (`ipc.proto`: "Receivers … treat unknown
/// enum values as UNSPECIFIED"); it keeps the number, so that it can be shown and logged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Wire<T> {
    /// A value of this build's schema. Its `Unspecified` variant is the wire's 0: the field
    /// was not set.
    Known(T),
    /// A number this build's schema does not have.
    Unknown(i32),
}

impl<T> Wire<T> {
    /// The value, if this build knows it.
    pub fn known(self) -> Option<T> {
        match self {
            Wire::Known(value) => Some(value),
            Wire::Unknown(_) => None,
        }
    }
}

impl<T: TryFrom<i32>> Wire<T> {
    /// Reads an enum field.
    fn read(raw: i32) -> Self {
        T::try_from(raw).map_or(Wire::Unknown(raw), Wire::Known)
    }
}

/// One terminal session as the daemon describes it: every field of the wire's `SessionInfo`
/// (spec §6.2; contract C-1.5).
///
/// Enum fields are [`Wire`] values: a value from a newer daemon is kept as `Unknown` and is
/// never an error. Only an id that is not an id makes a description unreadable.
///
/// A description has no sequence number. A client that follows the session events (see
/// [`StreamItem::Session`](crate::StreamItem::Session)) takes the newest event as the truth
/// and uses the reply of [`Client::session_create`] for the ids only: the reply may be older
/// than an event that was delivered before the call returned.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionInfo {
    /// The session's resource id. Never reused (spec §6.2).
    pub session: ResourceId,
    /// The surface the session is bound to; `None` when the daemon names none.
    pub surface: Option<SurfaceId>,
    /// The session's content document; `None` when the daemon names none.
    pub document: Option<DocumentId>,
    /// Where the session is in its life (spec §6.2). See also [`SessionInfo::domain_state`].
    pub state: Wire<pb::SessionState>,
    /// How the session's program ended. Present once the state is `Exited`.
    pub exit: Option<ExitStatus>,
    /// The PTY's width in cells.
    pub cols: u32,
    /// The PTY's height in cells.
    pub rows: u32,
    /// What the session was started with.
    pub launch: Option<LaunchSpec>,
    /// The sanitized, length-limited OSC 0/2 title (spec §8.1). Untrusted text.
    pub title: String,
    /// The last reported working directory, in the session's own environment.
    pub cwd: Option<EnvPath>,
    /// True exactly while `verification` is `Verified` (ADR-008).
    pub integrated: bool,
    /// The terminal modes a client needs to encode input (spec §5.7, §7.4), as on the wire:
    /// `mouse` is the raw number of a `pb::MouseMode`.
    pub modes: Option<pb::TerminalModes>,
    /// Where the session's verified channel stands (spec §5.4 rule 2; ADR-008 Amendment B).
    pub verification: Wire<pb::SessionVerification>,
    /// Why verification was lost; set while `verification` is `Lost`.
    pub verification_lost_reason: Wire<pb::VerificationLostReason>,
    /// Why the session runs, or ran, without shell integration. A surface MUST say so for
    /// `AccessDenied` (ADR-008 Amendment B).
    pub plain_reason: Wire<pb::SessionPlainReason>,
    /// Why the session is `Failed`; set while it is.
    pub failure_reason: Wire<pb::SessionFailureReason>,
    /// Some output was dropped or could not be parsed completely: the history has a gap.
    pub output_incomplete: bool,
    /// The shell has exited, but a program it started still holds the terminal.
    pub terminal_held: bool,
    /// The session is at its memory ceiling and does not read its program's output until
    /// history is trimmed (spec §5.6).
    pub memory_limited: bool,
}

impl SessionInfo {
    /// The session's state as the domain model has it (spec §6.2), or `None` for a state this
    /// build does not know (0, "unspecified", included).
    ///
    /// An `Exited` state without a status is an exit whose status is unknown; nothing is
    /// invented.
    #[must_use]
    pub fn domain_state(&self) -> Option<SessionState> {
        match self.state.known()? {
            pb::SessionState::Unspecified => None,
            pb::SessionState::Creating => Some(SessionState::Creating),
            pb::SessionState::Running => Some(SessionState::Running),
            pb::SessionState::Terminating => Some(SessionState::Terminating),
            pb::SessionState::Lost => Some(SessionState::Lost),
            pb::SessionState::Failed => Some(SessionState::Failed),
            pb::SessionState::Exited => {
                Some(SessionState::Exited(self.exit.unwrap_or(ExitStatus::Unknown)))
            }
        }
    }
}

/// An id field that may be absent: empty bytes are `None`, anything else must be an id.
fn optional_id<T>(
    bytes: &[u8],
    read: impl FnOnce(&[u8]) -> Result<T, IdError>,
) -> Result<Option<T>, IdError> {
    if bytes.is_empty() { Ok(None) } else { read(bytes).map(Some) }
}

impl TryFrom<pb::SessionInfo> for SessionInfo {
    type Error = IdError;

    /// Fails only for an id that is not a UUIDv7 of 16 bytes (the session id may not be
    /// absent either).
    fn try_from(info: pb::SessionInfo) -> Result<Self, IdError> {
        use pb::exit_status::Status;
        Ok(SessionInfo {
            session: ResourceId::from_bytes(&info.session_id)?,
            surface: optional_id(&info.surface_id, SurfaceId::from_bytes)?,
            document: optional_id(&info.document_id, DocumentId::from_bytes)?,
            state: Wire::read(info.state),
            exit: info.exit.map(|exit| match exit.status {
                Some(Status::Code(code)) => ExitStatus::Code(code),
                Some(Status::Signal(signal)) => ExitStatus::Signaled(signal),
                Some(Status::Unknown(_)) | None => ExitStatus::Unknown,
            }),
            cols: info.cols,
            rows: info.rows,
            launch: info.launch.map(Into::into),
            title: info.title,
            cwd: info.cwd.map(Into::into),
            integrated: info.integrated,
            modes: info.modes,
            verification: Wire::read(info.verification),
            verification_lost_reason: Wire::read(info.verification_lost_reason),
            plain_reason: Wire::read(info.plain_reason),
            failure_reason: Wire::read(info.failure_reason),
            output_incomplete: info.output_incomplete,
            terminal_held: info.terminal_held,
            memory_limited: info.memory_limited,
        })
    }
}

/// Why a list of sessions was not taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ListError {
    /// More than [`MAX_SESSIONS`] entries.
    Oversized,
    /// An entry with an id that is not an id.
    Malformed,
}

/// Reads the sessions of a list or subscribe reply, whole or not at all.
pub(crate) fn sessions_from_wire(
    sessions: Vec<pb::SessionInfo>,
) -> Result<Vec<SessionInfo>, ListError> {
    if sessions.len() > MAX_SESSIONS {
        return Err(ListError::Oversized);
    }
    sessions
        .into_iter()
        .map(SessionInfo::try_from)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| ListError::Malformed)
}

/// What a new session is started with (spec §3.4, §6.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSession {
    /// Program, arguments, working directory and environment overrides.
    pub launch: LaunchSpec,
    /// The pane's width in cells.
    pub cols: u16,
    /// The pane's height in cells.
    pub rows: u16,
    /// Start the program exactly as the launch spec says, without shell integration. Injection
    /// is on by default (spec §5.4).
    pub disable_shell_integration: bool,
}

/// A PTY size in cells, as the daemon put it into effect (spec §6.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionSize {
    /// Columns.
    pub cols: u32,
    /// Rows.
    pub rows: u32,
}

/// The `SessionInfo` of a reply, or the error for a reply that has none or a malformed one.
fn info_of(
    request: &'static str,
    session: Option<pb::SessionInfo>,
) -> Result<SessionInfo, ClientError> {
    session
        .and_then(|info| SessionInfo::try_from(info).ok())
        .ok_or(ClientError::UnexpectedReply { request })
}

impl Client {
    /// Starts a terminal session (spec §6.2, §6.6). The session belongs to the daemon and
    /// outlives this connection (spec §4.5).
    ///
    /// The reply describes the session as it was when the daemon answered: usually `Creating`
    /// or `Running`; a launch that failed is a session in state `Failed` with a
    /// `failure_reason`, not an error of this call.
    ///
    /// `key` makes the request idempotent, see [`OperationId`]: after
    /// [`ClientError::Disconnected`] or [`ClientError::Timeout`] call again with the same key,
    /// on a new connection if need be, and no second shell is started.
    ///
    /// # Errors
    ///
    /// [`ClientError::InvalidArgument`] when the launch spec cannot be put on the wire (a
    /// path that is not UTF-8); nothing is sent then.
    pub fn session_create(
        &self,
        key: OperationId,
        request: &NewSession,
    ) -> Result<SessionInfo, ClientError> {
        let launch = pb::LaunchSpec::try_from(&request.launch)?;
        let body = Request::SessionCreate(pb::SessionCreateRequest {
            launch: Some(launch),
            cols: u32::from(request.cols),
            rows: u32::from(request.rows),
            disable_shell_integration: request.disable_shell_integration,
        });
        match self.request_keyed(body, key)? {
            Reply::SessionCreate(created) => info_of("SessionCreate", created.session),
            _ => Err(ClientError::UnexpectedReply { request: "SessionCreate" }),
        }
    }

    /// Every session the daemon has, in the daemon's order.
    ///
    /// # Errors
    ///
    /// [`ClientError::OversizedReply`] for a list of more than [`MAX_SESSIONS`] sessions.
    pub fn session_list(&self) -> Result<Vec<SessionInfo>, ClientError> {
        let reply = self.request(Request::SessionList(pb::SessionListRequest {}))?;
        let Reply::SessionList(list) = reply else {
            return Err(ClientError::UnexpectedReply { request: "SessionList" });
        };
        sessions_from_wire(list.sessions).map_err(|error| match error {
            ListError::Oversized => {
                self.count_oversized();
                ClientError::OversizedReply { request: "SessionList", limit: MAX_SESSIONS }
            }
            ListError::Malformed => ClientError::UnexpectedReply { request: "SessionList" },
        })
    }

    /// Sends input bytes to a session and waits for the daemon's answer: the sequence number
    /// the daemon gave this input in the session's one input order (spec §6.3).
    ///
    /// The bytes are already encoded for the session's current modes (spec §7.4) and go to
    /// the daemon unchanged. For input that must not wait for an answer (typing), use
    /// [`Client::send_input`]. `key` as for [`Client::session_create`]: a repeated key is not
    /// typed twice and gets the same sequence number.
    pub fn session_input(
        &self,
        key: OperationId,
        session: ResourceId,
        data: &[u8],
    ) -> Result<u64, ClientError> {
        match self.request_keyed(input_request(session, data), key)? {
            Reply::SessionInput(taken) => Ok(taken.input_seq),
            _ => Err(ClientError::UnexpectedReply { request: "SessionInput" }),
        }
    }

    /// Asks for a PTY size; returns the size in effect after the daemon's clamping and its
    /// size-authority rules (spec §6.3), which may be another one.
    ///
    /// Carries no idempotency key: asking twice for a size is harmless.
    pub fn session_resize(
        &self,
        session: ResourceId,
        cols: u16,
        rows: u16,
    ) -> Result<SessionSize, ClientError> {
        let body = Request::SessionResize(pb::SessionResizeRequest {
            session_id: session.to_bytes().to_vec(),
            cols: u32::from(cols),
            rows: u32::from(rows),
        });
        match self.request(body)? {
            Reply::SessionResize(size) => Ok(SessionSize { cols: size.cols, rows: size.rows }),
            _ => Err(ClientError::UnexpectedReply { request: "SessionResize" }),
        }
    }

    /// Ends a session on the user's explicit request (spec §4.5 "Terminate session"). `force`
    /// skips the grace period. `key` as for [`Client::session_create`].
    ///
    /// This is the only call of this library that ends a session. Closing a connection, or
    /// dropping anything of this crate, never does.
    pub fn session_terminate(
        &self,
        key: OperationId,
        session: ResourceId,
        force: bool,
    ) -> Result<(), ClientError> {
        let body = Request::SessionTerminate(pb::SessionTerminateRequest {
            session_id: session.to_bytes().to_vec(),
            force,
        });
        match self.request_keyed(body, key)? {
            Reply::SessionTerminate(_) => Ok(()),
            _ => Err(ClientError::UnexpectedReply { request: "SessionTerminate" }),
        }
    }
}

/// The request that carries input bytes to a session.
pub(crate) fn input_request(session: ResourceId, data: &[u8]) -> Request {
    Request::SessionInput(pb::SessionInputRequest {
        session_id: session.to_bytes().to_vec(),
        data: data.to_vec(),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::PathBuf;

    use console_domain::ExecEnv;

    use super::*;
    // Every field set: an exited session with a launch spec, modes, and every reason.
    use crate::fake::wire_session as full_wire_info;

    #[test]
    fn every_wire_field_of_a_session_is_carried() {
        let wire = full_wire_info();
        let info = SessionInfo::try_from(wire.clone()).unwrap();
        assert_eq!(info.session.to_bytes().as_slice(), wire.session_id);
        assert_eq!(info.surface.unwrap().to_bytes().as_slice(), wire.surface_id);
        assert_eq!(info.document.unwrap().to_bytes().as_slice(), wire.document_id);
        assert_eq!(info.state, Wire::Known(pb::SessionState::Exited));
        assert_eq!(info.exit, Some(ExitStatus::Code(3)));
        assert_eq!(info.domain_state(), Some(SessionState::Exited(ExitStatus::Code(3))));
        assert_eq!((info.cols, info.rows), (120, 40));
        let launch = info.launch.unwrap();
        assert_eq!(launch.env, ExecEnv::Wsl { distro: "Ubuntu".into() });
        assert_eq!(
            (launch.program.as_str(), launch.args.as_slice()),
            ("/bin/bash", &["-l".to_owned()][..])
        );
        assert_eq!(launch.cwd, Some(EnvPath::Wsl { distro: "Ubuntu".into(), path: "/srv".into() }));
        assert_eq!(launch.env_overrides, [("A".to_owned(), "b".to_owned())]);
        assert_eq!(info.title, "a title");
        assert_eq!(info.cwd, Some(EnvPath::Host(PathBuf::from("C:\\src"))));
        assert!(info.integrated);
        // The modes are the wire's, an unknown mouse mode included.
        assert_eq!(info.modes, wire.modes);
        assert_eq!(info.verification, Wire::Known(pb::SessionVerification::Lost));
        assert_eq!(info.verification_lost_reason, Wire::Known(pb::VerificationLostReason::Revoked));
        assert_eq!(info.plain_reason, Wire::Known(pb::SessionPlainReason::AccessDenied));
        assert_eq!(info.failure_reason, Wire::Known(pb::SessionFailureReason::LimitReached));
        assert!(info.output_incomplete && info.terminal_held && info.memory_limited);
    }

    #[test]
    fn unknown_enum_values_are_kept_and_never_an_error() {
        let wire = pb::SessionInfo {
            state: 4_000,
            verification: 4_001,
            verification_lost_reason: 4_002,
            plain_reason: 4_003,
            failure_reason: -7,
            ..full_wire_info()
        };
        let info = SessionInfo::try_from(wire).expect("unknown values are not errors");
        assert_eq!(info.state, Wire::Unknown(4_000));
        assert_eq!(info.state.known(), None);
        assert_eq!(info.domain_state(), None);
        assert_eq!(info.verification, Wire::Unknown(4_001));
        assert_eq!(info.verification_lost_reason, Wire::Unknown(4_002));
        assert_eq!(info.plain_reason, Wire::Unknown(4_003));
        assert_eq!(info.failure_reason, Wire::Unknown(-7));
    }

    #[test]
    fn an_empty_description_reads_as_unspecified_everywhere() {
        // What a daemon older than contract C-1.5 sends for the fields it does not know.
        let wire = pb::SessionInfo {
            session_id: ResourceId::new().to_bytes().to_vec(),
            ..Default::default()
        };
        let info = SessionInfo::try_from(wire).unwrap();
        assert_eq!((info.surface, info.document), (None, None));
        assert_eq!(info.state, Wire::Known(pb::SessionState::Unspecified));
        assert_eq!(info.domain_state(), None, "unspecified is not a state");
        assert_eq!(info.verification, Wire::Known(pb::SessionVerification::Unspecified));
        assert_eq!(info.plain_reason, Wire::Known(pb::SessionPlainReason::Unspecified));
        assert_eq!(info.failure_reason, Wire::Known(pb::SessionFailureReason::Unspecified));
        assert_eq!((info.exit, info.launch, info.cwd, info.modes), (None, None, None, None));
    }

    #[test]
    fn every_known_state_maps_to_the_domain_state() {
        let state = |state: pb::SessionState, exit: Option<pb::exit_status::Status>| {
            let wire = pb::SessionInfo {
                state: state as i32,
                exit: exit.map(|status| pb::ExitStatus { status: Some(status) }),
                ..full_wire_info()
            };
            SessionInfo::try_from(wire).unwrap().domain_state()
        };
        use pb::exit_status::Status;
        assert_eq!(state(pb::SessionState::Creating, None), Some(SessionState::Creating));
        assert_eq!(state(pb::SessionState::Running, None), Some(SessionState::Running));
        assert_eq!(state(pb::SessionState::Terminating, None), Some(SessionState::Terminating));
        assert_eq!(state(pb::SessionState::Lost, None), Some(SessionState::Lost));
        assert_eq!(state(pb::SessionState::Failed, None), Some(SessionState::Failed));
        assert_eq!(
            state(pb::SessionState::Exited, Some(Status::Signal(9))),
            Some(SessionState::Exited(ExitStatus::Signaled(9)))
        );
        assert_eq!(
            state(pb::SessionState::Exited, Some(Status::Unknown(true))),
            Some(SessionState::Exited(ExitStatus::Unknown))
        );
        // Exited without a status: the status is unknown, not invented.
        assert_eq!(
            state(pb::SessionState::Exited, None),
            Some(SessionState::Exited(ExitStatus::Unknown))
        );
        // An exit status that has no arm this build knows.
        let odd =
            pb::SessionInfo { exit: Some(pb::ExitStatus { status: None }), ..full_wire_info() };
        assert_eq!(SessionInfo::try_from(odd).unwrap().exit, Some(ExitStatus::Unknown));
    }

    #[test]
    fn only_a_malformed_id_makes_a_description_unreadable() {
        let broken = |change: fn(&mut pb::SessionInfo)| {
            let mut wire = full_wire_info();
            change(&mut wire);
            SessionInfo::try_from(wire)
        };
        assert!(matches!(broken(|w| w.session_id.clear()), Err(IdError::WrongLength(0))));
        assert!(matches!(broken(|w| w.session_id = vec![1; 15]), Err(IdError::WrongLength(15))));
        assert!(matches!(broken(|w| w.session_id = vec![0; 16]), Err(IdError::NotV7(_))));
        assert!(matches!(broken(|w| w.surface_id = vec![1, 2, 3]), Err(IdError::WrongLength(3))));
        assert!(matches!(broken(|w| w.document_id = vec![0; 16]), Err(IdError::NotV7(_))));
        // Absent surface and document ids are fine.
        let bare = broken(|w| {
            w.surface_id.clear();
            w.document_id.clear();
        })
        .unwrap();
        assert_eq!((bare.surface, bare.document), (None, None));
    }

    #[test]
    fn a_list_is_taken_whole_or_not_at_all() {
        let good = || full_wire_info();
        assert_eq!(sessions_from_wire(vec![good(), good()]).unwrap().len(), 2);
        assert_eq!(sessions_from_wire(Vec::new()), Ok(Vec::new()));
        let mut bad = good();
        bad.session_id = vec![9];
        assert_eq!(sessions_from_wire(vec![good(), bad]), Err(ListError::Malformed));
        // At the limit, and one over it. Empty entries: the limit is checked first.
        let many = |n: usize| vec![pb::SessionInfo::default(); n];
        assert_eq!(sessions_from_wire(many(MAX_SESSIONS + 1)), Err(ListError::Oversized));
        assert_eq!(sessions_from_wire(many(MAX_SESSIONS)), Err(ListError::Malformed));
    }

    #[test]
    fn fresh_keys_are_sixteen_bytes_and_distinct() {
        let keys: HashSet<OperationId> = (0..2_000).map(|_| OperationId::fresh()).collect();
        assert_eq!(keys.len(), 2_000);
        let key = OperationId::fresh();
        assert_eq!(OperationId::from_bytes(key.to_bytes()), key);
        assert_eq!(key.to_bytes().len(), 16);
        // A UUID in text, for logs.
        assert_eq!(key.to_string().len(), 36);
        assert!(format!("{key:?}").starts_with("OperationId("));
    }
}

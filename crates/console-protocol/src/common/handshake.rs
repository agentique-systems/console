//! The connection handshake of the client and host protocols (spec §7.2).
//!
//! The first frame on every connection carries a [`pb::Hello`]: protocol versions, client kind
//! (gui, cli, crop, host), client version, capabilities. The daemon answers a
//! [`pb::HelloAck`] with the negotiated version, its own version, its channel, and its
//! [`DaemonInstanceId`], or an `IncompatibleVersion` error, and closes the connection. Same
//! major means compatible; minor versions only add (spec §7.2).

use super::error::{ErrorCode, RemoteError};
use super::pb;
use crate::endpoint::{Channel, ChannelError};
use crate::version::{NegotiationError, ProtocolVersion, negotiate};

/// Longest accepted version, capability, or channel string, in bytes.
pub const MAX_HANDSHAKE_STRING_LEN: usize = 128;

/// Most capabilities or version offers accepted in one handshake message.
pub const MAX_HANDSHAKE_LIST_LEN: usize = 64;

/// What kind of peer opened a connection (spec §7.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClientKind {
    /// The GUI.
    Gui,
    /// The CLI.
    Cli,
    /// A rich-output producer (spec §9).
    Crop,
    /// A session host, on its connection to the daemon (spec §6.3).
    Host,
}

impl ClientKind {
    fn to_wire(self) -> pb::ClientKind {
        match self {
            ClientKind::Gui => pb::ClientKind::Gui,
            ClientKind::Cli => pb::ClientKind::Cli,
            ClientKind::Crop => pb::ClientKind::Crop,
            ClientKind::Host => pb::ClientKind::Host,
        }
    }

    fn from_wire(kind: i32) -> Option<Self> {
        match pb::ClientKind::try_from(kind).ok()? {
            pb::ClientKind::Gui => Some(ClientKind::Gui),
            pb::ClientKind::Cli => Some(ClientKind::Cli),
            pb::ClientKind::Crop => Some(ClientKind::Crop),
            pb::ClientKind::Host => Some(ClientKind::Host),
            pb::ClientKind::Unspecified => None,
        }
    }
}

/// A random value chosen once per daemon process (spec §7.2). A client that reconnects and finds
/// another value is talking to another daemon process: every sequence number it holds is void.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DaemonInstanceId([u8; 16]);

impl DaemonInstanceId {
    /// A fresh instance ID (a UUIDv7: 74 random bits after a millisecond timestamp, so two
    /// daemon processes never share one).
    #[must_use]
    pub fn new() -> Self {
        Self(uuid::Uuid::now_v7().into_bytes())
    }

    /// An instance ID from its wire bytes.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// The wire bytes.
    #[must_use]
    pub const fn to_bytes(self) -> [u8; 16] {
        self.0
    }
}

impl Default for DaemonInstanceId {
    fn default() -> Self {
        Self::new()
    }
}

/// Why a handshake was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HandshakeError {
    /// The peers share no protocol major.
    #[error(transparent)]
    Incompatible(#[from] NegotiationError),
    /// The client kind is missing, unknown, or not served on this endpoint.
    #[error("client kind {0} is not accepted here")]
    KindNotAccepted(i32),
    /// A string or list exceeded the handshake limits.
    #[error("handshake field `{0}` exceeds its size limit")]
    FieldTooLarge(&'static str),
    /// The acknowledgement names a version the client never offered.
    #[error("daemon acknowledged protocol {0}, which was not offered")]
    UnofferedVersion(ProtocolVersion),
    /// The acknowledgement carries no negotiated version.
    #[error("acknowledgement without a negotiated version")]
    MissingVersion,
    /// The daemon instance ID is not 16 bytes.
    #[error("daemon instance id of {0} bytes")]
    BadInstanceId(usize),
    /// The channel name is not valid.
    #[error(transparent)]
    BadChannel(#[from] ChannelError),
}

/// A `Hello` the daemon accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedHello {
    /// The version both sides speak on this connection.
    pub negotiated: ProtocolVersion,
    /// The kind of peer.
    pub client_kind: ClientKind,
    /// The peer's version string, for diagnostics.
    pub client_version: String,
    /// Capabilities the peer announced; unknown ones are ignored.
    pub capabilities: Vec<String>,
}

/// A `HelloAck` the client accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedAck {
    /// The version both sides speak on this connection.
    pub negotiated: ProtocolVersion,
    /// The daemon's version string, for display.
    pub daemon_version: String,
    /// The release channel the daemon serves.
    pub channel: Channel,
    /// The daemon process's instance ID.
    pub instance: DaemonInstanceId,
    /// Capabilities the daemon announced.
    pub capabilities: Vec<String>,
    /// The build the daemon runs from (client 2.3, host 1.3); `None` for a daemon that runs
    /// from no build directory, or one of an earlier minor.
    pub build: Option<DaemonBuild>,
}

/// The longest build name (`console_platform::builds::MAX_NAME_LEN`).
pub const MAX_BUILD_NAME_LEN: usize = 64;

/// The build a daemon runs from (spec §6.8 "Binaries are installed at versioned paths"; since
/// client 2.3 / host 1.3): its name and when it was installed. Builds of one channel are ordered
/// by `(installed, name)`, so a GUI can tell that the daemon it found is older than its own build
/// and offer *Keep it running* (`stop_daemon` with `hand_over`) or *Restart the engine*.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DaemonBuild {
    /// When it was installed (milliseconds since the Unix epoch).
    pub installed: console_domain::time::Timestamp,
    /// Its name: 1 to [`MAX_BUILD_NAME_LEN`] ASCII letters, digits, `.`, `_`, `-`, not starting
    /// with `.` ([`valid_build_name`]).
    pub name: String,
}

/// Whether `name` is a build name (`console_platform::builds::valid_name`).
#[must_use]
pub fn valid_build_name(name: &str) -> bool {
    (1..=MAX_BUILD_NAME_LEN).contains(&name.len())
        && !name.starts_with('.')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// The build named by the `build` fields of a `HelloAck` or `DaemonStatusReply`: `None` when the
/// name is empty (no build directory, or a daemon of an earlier minor) or not a build name (it is
/// shown, never acted on).
#[must_use]
pub fn daemon_build(name: &str, installed_ms: u64) -> Option<DaemonBuild> {
    valid_build_name(name).then(|| DaemonBuild {
        installed: console_domain::time::Timestamp(installed_ms),
        name: name.to_owned(),
    })
}

/// Daemon side: names the build it runs from in its acknowledgement (since 2.3 / 1.3; a peer of
/// an earlier minor ignores the fields).
pub fn set_build(ack: &mut pb::HelloAck, build: Option<&DaemonBuild>) {
    ack.build = build.map(|b| b.name.clone()).unwrap_or_default();
    ack.build_installed_ms = build.map_or(0, |b| b.installed.0);
}

fn check_strings(field: &'static str, values: &[String]) -> Result<(), HandshakeError> {
    if values.len() > MAX_HANDSHAKE_LIST_LEN
        || values.iter().any(|v| v.len() > MAX_HANDSHAKE_STRING_LEN)
    {
        return Err(HandshakeError::FieldTooLarge(field));
    }
    Ok(())
}

/// The opening message of a client or session host.
#[must_use]
pub fn hello(
    kind: ClientKind,
    client_version: &str,
    supported: &[ProtocolVersion],
    capabilities: &[&str],
) -> pb::Hello {
    pb::Hello {
        supported: supported.iter().copied().map(Into::into).collect(),
        client_kind: kind.to_wire() as i32,
        client_version: client_version.to_owned(),
        capabilities: capabilities.iter().map(|c| (*c).to_owned()).collect(),
    }
}

/// Daemon side: validates a `Hello` against the versions this endpoint serves and the client
/// kinds it accepts.
pub fn accept_hello(
    hello: &pb::Hello,
    supported: &[ProtocolVersion],
    accepted_kinds: &[ClientKind],
) -> Result<AcceptedHello, HandshakeError> {
    if hello.supported.len() > MAX_HANDSHAKE_LIST_LEN {
        return Err(HandshakeError::FieldTooLarge("supported"));
    }
    if hello.client_version.len() > MAX_HANDSHAKE_STRING_LEN {
        return Err(HandshakeError::FieldTooLarge("client_version"));
    }
    check_strings("capabilities", &hello.capabilities)?;
    let client_kind = ClientKind::from_wire(hello.client_kind)
        .filter(|kind| accepted_kinds.contains(kind))
        .ok_or(HandshakeError::KindNotAccepted(hello.client_kind))?;
    let offered: Vec<ProtocolVersion> = hello.supported.iter().copied().map(Into::into).collect();
    let negotiated = negotiate(supported, &offered)?;
    Ok(AcceptedHello {
        negotiated,
        client_kind,
        client_version: hello.client_version.clone(),
        capabilities: hello.capabilities.clone(),
    })
}

/// Daemon side: the error a refused `Hello` is answered with. With no common major it says what
/// the daemon speaks (spec §6.8).
#[must_use]
pub fn refusal(
    error: &HandshakeError,
    supported: &[ProtocolVersion],
    daemon_version: &str,
) -> RemoteError {
    match error {
        HandshakeError::Incompatible(_) => {
            RemoteError::incompatible_version(error.to_string(), supported, daemon_version)
        }
        HandshakeError::KindNotAccepted(_) => {
            RemoteError::new(ErrorCode::PermissionDenied, error.to_string())
        }
        _ => RemoteError::new(ErrorCode::Unsupported, error.to_string()),
    }
}

/// Daemon side: the acknowledgement of an accepted `Hello`.
#[must_use]
pub fn hello_ack(
    accepted: &AcceptedHello,
    daemon_version: &str,
    capabilities: &[&str],
    channel: &Channel,
    instance: DaemonInstanceId,
) -> pb::HelloAck {
    pb::HelloAck {
        negotiated: Some(accepted.negotiated.into()),
        daemon_version: daemon_version.to_owned(),
        capabilities: capabilities.iter().map(|c| (*c).to_owned()).collect(),
        channel: channel.as_str().to_owned(),
        daemon_instance_id: instance.to_bytes().to_vec(),
        build: String::new(),
        build_installed_ms: 0,
    }
}

/// Client side: checks the acknowledgement against what the client offered.
pub fn check_ack(
    ack: &pb::HelloAck,
    offered: &[ProtocolVersion],
) -> Result<AcceptedAck, HandshakeError> {
    check_strings("capabilities", &ack.capabilities)?;
    if ack.daemon_version.len() > MAX_HANDSHAKE_STRING_LEN {
        return Err(HandshakeError::FieldTooLarge("daemon_version"));
    }
    let instance: [u8; 16] = ack
        .daemon_instance_id
        .as_slice()
        .try_into()
        .map_err(|_| HandshakeError::BadInstanceId(ack.daemon_instance_id.len()))?;
    let channel = Channel::new(ack.channel.clone())?;
    let negotiated: ProtocolVersion =
        ack.negotiated.map(Into::into).ok_or(HandshakeError::MissingVersion)?;
    let offered_minor =
        offered.iter().filter(|v| v.major == negotiated.major).map(|v| v.minor).max();
    if !offered_minor.is_some_and(|minor| negotiated.minor <= minor) {
        return Err(HandshakeError::UnofferedVersion(negotiated));
    }
    Ok(AcceptedAck {
        negotiated,
        daemon_version: ack.daemon_version.clone(),
        channel,
        instance: DaemonInstanceId::from_bytes(instance),
        capabilities: ack.capabilities.clone(),
        build: daemon_build(&ack.build, ack.build_installed_ms),
    })
}

impl From<ProtocolVersion> for pb::ProtocolVersion {
    fn from(v: ProtocolVersion) -> Self {
        pb::ProtocolVersion { major: v.major, minor: v.minor }
    }
}

impl From<pb::ProtocolVersion> for ProtocolVersion {
    fn from(v: pb::ProtocolVersion) -> Self {
        ProtocolVersion::new(v.major, v.minor)
    }
}

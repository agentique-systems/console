//! The framed channel between the daemon and `console-wsl-host` (spec §6.8, §6.5).
//!
//! The channel runs over the stdio pipes of the `wsl.exe` process that started the host
//! (spec §6.5: "inherited handles only; nothing listens"). It multiplexes every session of one
//! distribution and carries "a minimal subset of the §6.5 protocol: spawn, input, resize,
//! signal, output, exit, with per-session flow control" (spec §6.8).
//!
//! # Wire format
//!
//! A frame is a 4-byte big-endian payload length followed by the payload. The payload is one
//! kind byte and the fields of that kind, in order:
//!
//! - integers are big-endian (`u8`, `u16`, `u32`, `i32`);
//! - text and byte strings are a `u32` length followed by the bytes (text must be UTF-8);
//! - an optional value is a `u8` flag (0 or 1) followed by the value when the flag is 1;
//! - a list is a `u32` count followed by the items.
//!
//! The encoding is hand-written and depends on nothing, because the host is a small static
//! binary (spec §12). It is not designed to evolve: the host is installed by the daemon under a
//! versioned name and **pinned to the daemon's version**, so both ends always speak the same
//! revision. The handshake frames ([`HostMessage::Hello`], [`HostEvent::Ready`]) begin with a
//! magic number and [`HOST_PROTOCOL_VERSION`]; a mismatch, an unknown kind, a short payload, or
//! trailing bytes are typed errors ([`HostChannelError`]), and every error is fatal for the
//! channel.
//!
//! # Trust (spec §13.1)
//!
//! The host is a trusted relay inside a user-writable environment. Everything it reports from
//! the distribution — output bytes, paths, names, error text — is untrusted, like PTY output.
//! The codec validates structure only. **Output and input payloads are raw bytes that the
//! channel never inspects or converts** ([`RawBytes`]).
//!
//! # Deviation from the message list in the work-package brief
//!
//! [`HostEvent::InputAck`] is added. Without a credit for input the daemon's bounded input
//! queue (spec §6.4) would empty into an unbounded queue in the host whenever a program stops
//! reading its terminal, or the host would block on one PTY and stall every session of the
//! distribution. It mirrors [`HostMessage::Ack`] and uses the same [`crate::flow`] types.

use std::fmt;

use console_domain::ExitStatus;

use crate::install::HostArch;

/// Revision of the channel. The host is pinned to the daemon that installed it, so the two
/// must be equal; there is no negotiation.
pub const HOST_PROTOCOL_VERSION: u32 = 1;

/// First field of both handshake frames: `CNSH`. It tells a host apart from anything else that
/// may write to the pipe (for example an error message printed by `wsl.exe`).
pub const HOST_MAGIC: u32 = 0x434E_5348;

/// Size of the length prefix in bytes.
pub const HEADER_LEN: usize = 4;

/// Default upper bound for one frame's payload: 1 MiB *(tunable)*. A frame that declares more
/// is refused when its header arrives, before any of its payload is buffered.
pub const DEFAULT_MAX_FRAME_LEN: usize = 1024 * 1024;

/// Target size of the payload of one output or input frame: 64 KiB *(tunable)*. Senders split
/// larger data. Small frames keep one busy session from delaying the frames of the others on
/// the shared pipe. The codec does not enforce this bound; senders do.
pub const DATA_CHUNK_TARGET: usize = 64 * 1024;

/// Identifies one session on one channel. The daemon picks the value in [`Spawn`] and maps it
/// to its own `TerminalSessionId`; the host never sees the durable identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ChannelSession(pub u32);

/// Raw bytes relayed between a PTY and the daemon. The channel never looks inside.
///
/// `Debug` prints the length only: terminal output and typed input (which may be a password)
/// must not reach a log (CLAUDE.md "never log terminal output or secrets").
#[derive(Clone, PartialEq, Eq, Default)]
pub struct RawBytes(pub Vec<u8>);

impl fmt::Debug for RawBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RawBytes({} bytes)", self.0.len())
    }
}

impl From<Vec<u8>> for RawBytes {
    fn from(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }
}

impl From<&[u8]> for RawBytes {
    fn from(bytes: &[u8]) -> Self {
        Self(bytes.to_vec())
    }
}

/// The per-session nonce that makes shell-integration markers `Verified` (spec §5.4). It
/// travels inside the channel so that it "never appears on any command line". `Debug` never
/// prints it.
#[derive(Clone, PartialEq, Eq)]
pub struct Nonce(pub String);

impl fmt::Debug for Nonce {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Nonce(<redacted>)")
    }
}

/// Terminal size in cells and pixels, as `TIOCSWINSZ` takes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TermSize {
    /// Columns.
    pub cols: u16,
    /// Rows.
    pub rows: u16,
    /// Width of the text area in pixels; 0 when unknown.
    pub pixel_width: u16,
    /// Height of the text area in pixels; 0 when unknown.
    pub pixel_height: u16,
}

/// The signals the daemon asks the host to send to a session's process group (spec §6.6,
/// row "WSL2"). An interrupt is not a signal here: it is the Ctrl-C byte sent as input, and the
/// line discipline of the Linux PTY turns it into `SIGINT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostSignal {
    /// Graceful end: `SIGHUP` to the process group.
    Hangup,
    /// Forced end: `SIGKILL` to the process group.
    Kill,
}

/// Which way [`HostMessage::Translate`] converts, with `wslpath` semantics (spec §11.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TranslateDirection {
    /// A Windows path to a path inside the distribution (`wslpath -u`).
    ToWsl,
    /// A path inside the distribution to a Windows path (`wslpath -w`).
    ToWindows,
}

/// What a [`Spawn`] request carries: the launch spec of a session in the distribution's own
/// syntax (spec §6.6 "explicit Launch Spec").
///
/// `Debug` prints the names of the environment overrides and never their values: a value may be
/// the CROP token of the session (spec §8.2) or another secret.
#[derive(Clone, PartialEq, Eq)]
pub struct Spawn {
    /// Identifier the daemon chose for the new session. It must not be in use on this channel.
    pub session: ChannelSession,
    /// Program to run: a POSIX path, or a name the host looks up in the session's `PATH`.
    pub program: String,
    /// Arguments, not including the program name.
    pub args: Vec<String>,
    /// Initial working directory inside the distribution; `None` is the user's home.
    pub cwd: Option<String>,
    /// Environment overrides, applied on top of the distribution's login environment
    /// (spec §6.6 "WSL2").
    pub env: Vec<(String, String)>,
    /// Initial terminal size.
    pub size: TermSize,
    /// Flow-control window of this session in bytes, for output and for input
    /// (see [`crate::flow`]).
    pub window: u32,
    /// Session nonce for the injected shell integration (spec §5.4); `None` when integration
    /// is disabled for the surface.
    pub nonce: Option<Nonce>,
}

impl fmt::Debug for Spawn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let env_names: Vec<&str> = self.env.iter().map(|(name, _)| name.as_str()).collect();
        f.debug_struct("Spawn")
            .field("session", &self.session)
            .field("program", &self.program)
            .field("args", &self.args)
            .field("cwd", &self.cwd)
            .field("env_names", &env_names)
            .field("size", &self.size)
            .field("window", &self.window)
            .field("nonce", &self.nonce)
            .finish()
    }
}

/// Daemon → host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostMessage {
    /// First frame on the channel.
    Hello {
        /// The daemon's [`HOST_PROTOCOL_VERSION`].
        version: u32,
    },
    /// Allocate a Linux PTY and start a program on it. Answered by [`HostEvent::Spawned`] or
    /// by [`HostEvent::Error`] scoped to the session.
    Spawn(Spawn),
    /// Bytes for the session's PTY. They count against the session's input window until the
    /// host acknowledges them with [`HostEvent::InputAck`].
    Input {
        /// Target session.
        session: ChannelSession,
        /// Raw bytes, at most the input window allows.
        data: RawBytes,
    },
    /// Resize the session's PTY (the kernel sends `SIGWINCH`).
    Resize {
        /// Target session.
        session: ChannelSession,
        /// New size.
        size: TermSize,
    },
    /// Send a signal to the session's process group.
    Signal {
        /// Target session.
        session: ChannelSession,
        /// Signal to send.
        signal: HostSignal,
    },
    /// Flow-control credit: the daemon has parsed `bytes` more bytes of the session's output,
    /// so the host may read that much more from the PTY (spec §6.4).
    Ack {
        /// Session the credit belongs to.
        session: ChannelSession,
        /// Number of output bytes acknowledged.
        bytes: u32,
    },
    /// Translate a path inside the distribution, where its mounts and links are known
    /// (spec §11.3 "the translation runs in the session host"). Answered by
    /// [`HostEvent::Translated`] or by [`HostEvent::Error`] scoped to the request.
    Translate {
        /// Identifier echoed in the answer.
        request: u32,
        /// Direction of the translation.
        direction: TranslateDirection,
        /// The path to translate.
        path: String,
    },
    /// Hang up every remaining session and exit. Closing the pipe has the same effect.
    Shutdown,
}

/// What the host reports about itself and the distribution when it starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ready {
    /// The host's [`HOST_PROTOCOL_VERSION`].
    pub version: u32,
    /// Architecture the host was built for.
    pub arch: HostArch,
    /// The distribution's hostname, which its sessions put into `file://` URIs
    /// (spec §11.3; see [`crate::uri`]).
    pub hostname: String,
    /// Numeric user the host runs as. Never 0: [`HostCodec::decode_event`] refuses a `Ready`
    /// from a host that runs as root with [`HostChannelError::RootHost`] (spec §6.8 "never as
    /// root"; the install plan already refuses root before the host is started).
    pub uid: u32,
    /// Name of that user.
    pub user: String,
    /// The user's home directory.
    pub home: String,
    /// The user's login shell from `/etc/passwd` (spec §6.8 "not assumed").
    pub shell: String,
    /// Directory below which the distribution mounts the Windows drives, taken from its mount
    /// table; `None` when it mounts none. Feeds [`crate::path::DistroMounts`].
    pub automount_root: Option<String>,
}

/// What an [`HostEvent::Error`] refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorScope {
    /// The channel as a whole; the host exits after sending it.
    Channel,
    /// One session.
    Session(ChannelSession),
    /// One [`HostMessage::Translate`] request.
    Request(u32),
}

/// Typed error codes of the host (spec §13.2 "protocol validation with typed errors").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostErrorCode {
    /// The daemon sent something the host could not accept (a codec error, a duplicate or
    /// unknown session, a flow-control violation).
    Protocol,
    /// The PTY could not be allocated or the program could not be started.
    SpawnFailed,
    /// The message names a session the host does not have.
    UnknownSession,
    /// The path has no translation.
    TranslateFailed,
    /// Reading or writing a PTY failed.
    Io,
    /// Anything else.
    Internal,
}

/// Host → daemon. Every text field is untrusted (spec §13.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostEvent {
    /// First frame on the channel.
    Ready(Ready),
    /// The session's program is running.
    Spawned {
        /// The session.
        session: ChannelSession,
        /// Process ID of the program inside the distribution.
        pid: u32,
    },
    /// Bytes read from the session's PTY, unmodified. They count against the session's output
    /// window until the daemon acknowledges them with [`HostMessage::Ack`].
    Output {
        /// The session.
        session: ChannelSession,
        /// Raw PTY output.
        data: RawBytes,
    },
    /// Flow-control credit for input: the host has written `bytes` more bytes to the PTY.
    InputAck {
        /// Session the credit belongs to.
        session: ChannelSession,
        /// Number of input bytes acknowledged.
        bytes: u32,
    },
    /// The session's program ended and all of its output has been sent. Last event of a
    /// session.
    Exited {
        /// The session.
        session: ChannelSession,
        /// How the program ended.
        status: ExitStatus,
    },
    /// The working directory of the session's foreground process changed, in POSIX form. The
    /// daemon stores it as `EnvPath::Wsl` (spec §6.8).
    Cwd {
        /// The session.
        session: ChannelSession,
        /// Absolute POSIX path inside the distribution.
        path: String,
    },
    /// Answer to [`HostMessage::Translate`].
    Translated {
        /// The request identifier.
        request: u32,
        /// The translated path.
        path: String,
    },
    /// Something failed.
    Error {
        /// What the error refers to.
        scope: ErrorScope,
        /// Typed code.
        code: HostErrorCode,
        /// Text for the log; untrusted.
        message: String,
    },
}

/// A failure of the channel. Every variant is fatal: the stream position is no longer
/// trustworthy, so the caller closes the pipe, and the sessions of the distribution become
/// `Lost` (spec §6.8 "Lifecycle interactions").
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HostChannelError {
    /// A frame's declared or encoded length exceeds the codec's limit.
    #[error("frame of {len} bytes exceeds the limit of {max} bytes")]
    FrameTooLarge {
        /// Payload length in bytes.
        len: usize,
        /// Configured maximum.
        max: usize,
    },
    /// A frame with an empty payload: it has no kind.
    #[error("frame with an empty payload")]
    EmptyFrame,
    /// The stream ended in the middle of a frame.
    #[error("the stream ended inside a frame ({buffered} bytes buffered)")]
    Truncated {
        /// Bytes received after the last complete frame.
        buffered: usize,
    },
    /// The kind byte is not one this revision defines. The host is pinned to the daemon's
    /// version, so this is never "a newer peer".
    #[error("unknown frame kind {kind:#04x}")]
    UnknownKind {
        /// The kind byte.
        kind: u8,
    },
    /// The payload does not match the layout of its kind.
    #[error("malformed frame of kind {kind:#04x}: {what}")]
    Malformed {
        /// The kind byte.
        kind: u8,
        /// What was wrong.
        what: &'static str,
    },
    /// A handshake frame does not start with [`HOST_MAGIC`]: the peer is not a Console host.
    #[error("handshake with the wrong magic number {found:#010x}")]
    BadMagic {
        /// The value found.
        found: u32,
    },
    /// The peer speaks another revision of the channel.
    #[error("channel version mismatch: ours is {ours}, the peer's is {theirs}")]
    VersionMismatch {
        /// [`HOST_PROTOCOL_VERSION`] of this build.
        ours: u32,
        /// The version in the peer's handshake frame.
        theirs: u32,
    },
    /// The first frame was not the handshake frame.
    #[error("expected the handshake frame, got kind {kind:#04x}")]
    HandshakeExpected {
        /// Kind of the frame that arrived instead.
        kind: u8,
    },
    /// A second handshake frame arrived.
    #[error("a second handshake frame")]
    DuplicateHandshake,
    /// The host reports that it runs as root (user ID 0). The daemon never uses such a host
    /// (spec §6.8 "never as root"); it closes the channel, which ends the host.
    #[error("the session host runs as root")]
    RootHost,
}

// Kind bytes. Messages and events use disjoint ranges, so a frame fed to the wrong decoder is
// an unknown kind.
const MSG_HELLO: u8 = 0x01;
const MSG_SPAWN: u8 = 0x02;
const MSG_INPUT: u8 = 0x03;
const MSG_RESIZE: u8 = 0x04;
const MSG_SIGNAL: u8 = 0x05;
const MSG_ACK: u8 = 0x06;
const MSG_TRANSLATE: u8 = 0x07;
const MSG_SHUTDOWN: u8 = 0x08;

const EV_READY: u8 = 0x81;
const EV_SPAWNED: u8 = 0x82;
const EV_OUTPUT: u8 = 0x83;
const EV_INPUT_ACK: u8 = 0x84;
const EV_EXITED: u8 = 0x85;
const EV_CWD: u8 = 0x86;
const EV_TRANSLATED: u8 = 0x87;
const EV_ERROR: u8 = 0x88;

/// Encodes and decodes the frames of one end of the channel. Sans-I/O: the caller feeds it the
/// bytes it read from the pipe and writes out the bytes it produces.
///
/// One codec serves one end: the daemon calls [`encode_message`](Self::encode_message) and
/// [`decode_event`](Self::decode_event), the host the other pair. After a decoding error the
/// codec stays failed and returns the same error again.
#[derive(Debug, Clone)]
pub struct HostCodec {
    max_frame_len: usize,
    /// Received bytes; everything before `consumed` has been decoded.
    received: Vec<u8>,
    consumed: usize,
    handshake_seen: bool,
    failed: Option<HostChannelError>,
}

impl Default for HostCodec {
    fn default() -> Self {
        Self::new()
    }
}

impl HostCodec {
    /// A codec with [`DEFAULT_MAX_FRAME_LEN`].
    #[must_use]
    pub const fn new() -> Self {
        Self::with_max_frame_len(DEFAULT_MAX_FRAME_LEN)
    }

    /// A codec with a custom payload limit, capped at `u32::MAX` (the largest length the header
    /// can carry).
    #[must_use]
    pub const fn with_max_frame_len(max_frame_len: usize) -> Self {
        let cap = u32::MAX as usize;
        Self {
            max_frame_len: if max_frame_len > cap { cap } else { max_frame_len },
            received: Vec::new(),
            consumed: 0,
            handshake_seen: false,
            failed: None,
        }
    }

    /// The payload limit in bytes.
    #[must_use]
    pub const fn max_frame_len(&self) -> usize {
        self.max_frame_len
    }

    /// Number of received bytes that are not yet part of a decoded frame.
    #[must_use]
    pub fn buffered(&self) -> usize {
        self.received.len() - self.consumed
    }

    /// Appends bytes read from the pipe. Call a `decode_*` method until it returns `Ok(None)`
    /// before feeding more, so that the buffer stays near one frame in size.
    ///
    /// A codec that has failed takes no more input: it buffers nothing and returns the error it
    /// failed with.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<(), HostChannelError> {
        if let Some(error) = &self.failed {
            return Err(error.clone());
        }
        if self.consumed > 0 && self.consumed >= self.received.len() / 2 {
            self.received.drain(..self.consumed);
            self.consumed = 0;
        }
        self.received.extend_from_slice(bytes);
        Ok(())
    }

    /// Call when the pipe reports end of stream: an error if it ended inside a frame.
    pub fn finish(&self) -> Result<(), HostChannelError> {
        if let Some(error) = &self.failed {
            return Err(error.clone());
        }
        match self.buffered() {
            0 => Ok(()),
            buffered => Err(HostChannelError::Truncated { buffered }),
        }
    }

    /// Appends one frame holding `message` to `out`. On error `out` is unchanged.
    pub fn encode_message(
        &self,
        message: &HostMessage,
        out: &mut Vec<u8>,
    ) -> Result<(), HostChannelError> {
        self.encode_frame(out, |w| write_message(w, message))
    }

    /// Appends one frame holding `event` to `out`. On error `out` is unchanged.
    pub fn encode_event(
        &self,
        event: &HostEvent,
        out: &mut Vec<u8>,
    ) -> Result<(), HostChannelError> {
        self.encode_frame(out, |w| write_event(w, event))
    }

    /// Decodes the next event from the fed bytes (daemon side). `Ok(None)` means more bytes
    /// are needed. The first event must be [`HostEvent::Ready`] with this build's version.
    pub fn decode_event(&mut self) -> Result<Option<HostEvent>, HostChannelError> {
        self.decode_frame(EV_READY, read_event)
    }

    /// Decodes the next message from the fed bytes (host side). `Ok(None)` means more bytes
    /// are needed. The first message must be [`HostMessage::Hello`] with this build's version.
    pub fn decode_message(&mut self) -> Result<Option<HostMessage>, HostChannelError> {
        self.decode_frame(MSG_HELLO, read_message)
    }

    fn encode_frame(
        &self,
        out: &mut Vec<u8>,
        write: impl FnOnce(&mut Vec<u8>) -> Result<(), HostChannelError>,
    ) -> Result<(), HostChannelError> {
        let start = out.len();
        out.extend_from_slice(&[0; HEADER_LEN]);
        let result = write(out).and_then(|()| {
            let len = out.len() - start - HEADER_LEN;
            match u32::try_from(len) {
                Ok(header) if len <= self.max_frame_len => Ok(header),
                _ => Err(HostChannelError::FrameTooLarge { len, max: self.max_frame_len }),
            }
        });
        match result {
            Ok(header) => {
                out[start..start + HEADER_LEN].copy_from_slice(&header.to_be_bytes());
                Ok(())
            }
            Err(error) => {
                out.truncate(start);
                Err(error)
            }
        }
    }

    fn decode_frame<T>(
        &mut self,
        handshake_kind: u8,
        read: impl FnOnce(u8, &mut Reader<'_>) -> Result<T, HostChannelError>,
    ) -> Result<Option<T>, HostChannelError> {
        if let Some(error) = &self.failed {
            return Err(error.clone());
        }
        match self.try_decode(handshake_kind, read) {
            Ok(decoded) => Ok(decoded),
            Err(error) => {
                // Nothing after a bad frame can be trusted; drop it.
                self.received.clear();
                self.consumed = 0;
                self.failed = Some(error.clone());
                Err(error)
            }
        }
    }

    fn try_decode<T>(
        &mut self,
        handshake_kind: u8,
        read: impl FnOnce(u8, &mut Reader<'_>) -> Result<T, HostChannelError>,
    ) -> Result<Option<T>, HostChannelError> {
        let available = &self.received[self.consumed..];
        let Some((header, body)) = available.split_first_chunk::<HEADER_LEN>() else {
            return Ok(None);
        };
        // The limit is checked on the header alone, before the payload is buffered.
        let len = usize::try_from(u32::from_be_bytes(*header)).unwrap_or(usize::MAX);
        if len > self.max_frame_len {
            return Err(HostChannelError::FrameTooLarge { len, max: self.max_frame_len });
        }
        if len == 0 {
            return Err(HostChannelError::EmptyFrame);
        }
        let Some(payload) = body.get(..len) else { return Ok(None) };
        let (kind, fields) = (payload[0], &payload[1..]);

        if kind == handshake_kind {
            if self.handshake_seen {
                return Err(HostChannelError::DuplicateHandshake);
            }
        } else if !self.handshake_seen {
            return Err(HostChannelError::HandshakeExpected { kind });
        }

        let mut reader = Reader { kind, rest: fields };
        let decoded = read(kind, &mut reader)?;
        reader.finish()?;
        self.handshake_seen = true;
        self.consumed += HEADER_LEN + len;
        if self.consumed == self.received.len() {
            self.received.clear();
            self.consumed = 0;
        }
        Ok(Some(decoded))
    }
}

// --- encoding --------------------------------------------------------------------------------

/// Writes a length that must fit the `u32` of the wire format.
fn put_len(out: &mut Vec<u8>, len: usize) -> Result<(), HostChannelError> {
    let len = u32::try_from(len)
        .map_err(|_| HostChannelError::FrameTooLarge { len, max: u32::MAX as usize })?;
    out.extend_from_slice(&len.to_be_bytes());
    Ok(())
}

fn put_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), HostChannelError> {
    put_len(out, bytes.len())?;
    out.extend_from_slice(bytes);
    Ok(())
}

fn put_text(out: &mut Vec<u8>, text: &str) -> Result<(), HostChannelError> {
    put_bytes(out, text.as_bytes())
}

fn put_optional_text(out: &mut Vec<u8>, text: Option<&str>) -> Result<(), HostChannelError> {
    match text {
        None => out.push(0),
        Some(text) => {
            out.push(1);
            put_text(out, text)?;
        }
    }
    Ok(())
}

fn put_size(out: &mut Vec<u8>, size: TermSize) {
    put_u16(out, size.cols);
    put_u16(out, size.rows);
    put_u16(out, size.pixel_width);
    put_u16(out, size.pixel_height);
}

fn write_message(out: &mut Vec<u8>, message: &HostMessage) -> Result<(), HostChannelError> {
    match message {
        HostMessage::Hello { version } => {
            out.push(MSG_HELLO);
            put_u32(out, HOST_MAGIC);
            put_u32(out, *version);
        }
        HostMessage::Spawn(spawn) => {
            out.push(MSG_SPAWN);
            put_u32(out, spawn.session.0);
            put_text(out, &spawn.program)?;
            put_len(out, spawn.args.len())?;
            for arg in &spawn.args {
                put_text(out, arg)?;
            }
            put_optional_text(out, spawn.cwd.as_deref())?;
            put_len(out, spawn.env.len())?;
            for (name, value) in &spawn.env {
                put_text(out, name)?;
                put_text(out, value)?;
            }
            put_size(out, spawn.size);
            put_u32(out, spawn.window);
            put_optional_text(out, spawn.nonce.as_ref().map(|nonce| nonce.0.as_str()))?;
        }
        HostMessage::Input { session, data } => {
            out.push(MSG_INPUT);
            put_u32(out, session.0);
            put_bytes(out, &data.0)?;
        }
        HostMessage::Resize { session, size } => {
            out.push(MSG_RESIZE);
            put_u32(out, session.0);
            put_size(out, *size);
        }
        HostMessage::Signal { session, signal } => {
            out.push(MSG_SIGNAL);
            put_u32(out, session.0);
            out.push(match signal {
                HostSignal::Hangup => 1,
                HostSignal::Kill => 2,
            });
        }
        HostMessage::Ack { session, bytes } => {
            out.push(MSG_ACK);
            put_u32(out, session.0);
            put_u32(out, *bytes);
        }
        HostMessage::Translate { request, direction, path } => {
            out.push(MSG_TRANSLATE);
            put_u32(out, *request);
            out.push(match direction {
                TranslateDirection::ToWsl => 1,
                TranslateDirection::ToWindows => 2,
            });
            put_text(out, path)?;
        }
        HostMessage::Shutdown => out.push(MSG_SHUTDOWN),
    }
    Ok(())
}

fn write_event(out: &mut Vec<u8>, event: &HostEvent) -> Result<(), HostChannelError> {
    match event {
        HostEvent::Ready(ready) => {
            out.push(EV_READY);
            put_u32(out, HOST_MAGIC);
            put_u32(out, ready.version);
            out.push(match ready.arch {
                HostArch::X86_64 => 1,
                HostArch::Aarch64 => 2,
            });
            put_text(out, &ready.hostname)?;
            put_u32(out, ready.uid);
            put_text(out, &ready.user)?;
            put_text(out, &ready.home)?;
            put_text(out, &ready.shell)?;
            put_optional_text(out, ready.automount_root.as_deref())?;
        }
        HostEvent::Spawned { session, pid } => {
            out.push(EV_SPAWNED);
            put_u32(out, session.0);
            put_u32(out, *pid);
        }
        HostEvent::Output { session, data } => {
            out.push(EV_OUTPUT);
            put_u32(out, session.0);
            put_bytes(out, &data.0)?;
        }
        HostEvent::InputAck { session, bytes } => {
            out.push(EV_INPUT_ACK);
            put_u32(out, session.0);
            put_u32(out, *bytes);
        }
        HostEvent::Exited { session, status } => {
            out.push(EV_EXITED);
            put_u32(out, session.0);
            let (tag, value) = match status {
                ExitStatus::Code(code) => (1, *code),
                ExitStatus::Signaled(signal) => (2, *signal),
                ExitStatus::Unknown => (3, 0),
            };
            out.push(tag);
            out.extend_from_slice(&value.to_be_bytes());
        }
        HostEvent::Cwd { session, path } => {
            out.push(EV_CWD);
            put_u32(out, session.0);
            put_text(out, path)?;
        }
        HostEvent::Translated { request, path } => {
            out.push(EV_TRANSLATED);
            put_u32(out, *request);
            put_text(out, path)?;
        }
        HostEvent::Error { scope, code, message } => {
            out.push(EV_ERROR);
            let (tag, id) = match scope {
                ErrorScope::Channel => (1, 0),
                ErrorScope::Session(session) => (2, session.0),
                ErrorScope::Request(request) => (3, *request),
            };
            out.push(tag);
            put_u32(out, id);
            out.push(match code {
                HostErrorCode::Protocol => 1,
                HostErrorCode::SpawnFailed => 2,
                HostErrorCode::UnknownSession => 3,
                HostErrorCode::TranslateFailed => 4,
                HostErrorCode::Io => 5,
                HostErrorCode::Internal => 6,
            });
            put_text(out, message)?;
        }
    }
    Ok(())
}

// --- decoding --------------------------------------------------------------------------------

/// Reads the fields of one payload. Every read is bounds-checked; nothing is allocated for a
/// length the payload cannot back.
struct Reader<'a> {
    kind: u8,
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    fn malformed(&self, what: &'static str) -> HostChannelError {
        HostChannelError::Malformed { kind: self.kind, what }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], HostChannelError> {
        let Some((head, tail)) = self.rest.split_at_checked(len) else {
            return Err(self.malformed("the payload is shorter than its fields"));
        };
        self.rest = tail;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], HostChannelError> {
        let mut out = [0; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }

    fn u8(&mut self) -> Result<u8, HostChannelError> {
        Ok(self.array::<1>()?[0])
    }

    fn u16(&mut self) -> Result<u16, HostChannelError> {
        Ok(u16::from_be_bytes(self.array()?))
    }

    fn u32(&mut self) -> Result<u32, HostChannelError> {
        Ok(u32::from_be_bytes(self.array()?))
    }

    fn i32(&mut self) -> Result<i32, HostChannelError> {
        Ok(i32::from_be_bytes(self.array()?))
    }

    fn len(&mut self) -> Result<usize, HostChannelError> {
        let len = self.u32()?;
        usize::try_from(len).map_err(|_| self.malformed("a length does not fit this platform"))
    }

    fn bytes(&mut self) -> Result<&'a [u8], HostChannelError> {
        let len = self.len()?;
        self.take(len)
    }

    fn text(&mut self) -> Result<String, HostChannelError> {
        let bytes = self.bytes()?;
        match std::str::from_utf8(bytes) {
            Ok(text) => Ok(text.to_owned()),
            Err(_) => Err(self.malformed("a text field is not UTF-8")),
        }
    }

    fn optional_text(&mut self) -> Result<Option<String>, HostChannelError> {
        match self.u8()? {
            0 => Ok(None),
            1 => self.text().map(Some),
            _ => Err(self.malformed("an optional flag is neither 0 nor 1")),
        }
    }

    /// A list count. Each item takes at least `min_item_len` bytes, so a count the payload
    /// cannot back is refused before anything is allocated.
    fn count(&mut self, min_item_len: usize) -> Result<usize, HostChannelError> {
        let count = self.len()?;
        if count > self.rest.len() / min_item_len {
            return Err(self.malformed("a list is longer than the payload"));
        }
        Ok(count)
    }

    fn size(&mut self) -> Result<TermSize, HostChannelError> {
        Ok(TermSize {
            cols: self.u16()?,
            rows: self.u16()?,
            pixel_width: self.u16()?,
            pixel_height: self.u16()?,
        })
    }

    fn session(&mut self) -> Result<ChannelSession, HostChannelError> {
        self.u32().map(ChannelSession)
    }

    /// The magic number and the version that open both handshake frames. Checked before any
    /// other field, because another revision may lay the rest out differently.
    fn handshake(&mut self) -> Result<u32, HostChannelError> {
        let magic = self.u32()?;
        if magic != HOST_MAGIC {
            return Err(HostChannelError::BadMagic { found: magic });
        }
        let version = self.u32()?;
        if version != HOST_PROTOCOL_VERSION {
            return Err(HostChannelError::VersionMismatch {
                ours: HOST_PROTOCOL_VERSION,
                theirs: version,
            });
        }
        Ok(version)
    }

    fn finish(&self) -> Result<(), HostChannelError> {
        if self.rest.is_empty() {
            Ok(())
        } else {
            Err(self.malformed("bytes after the last field"))
        }
    }
}

fn read_message(kind: u8, r: &mut Reader<'_>) -> Result<HostMessage, HostChannelError> {
    Ok(match kind {
        MSG_HELLO => HostMessage::Hello { version: r.handshake()? },
        MSG_SPAWN => {
            let session = r.session()?;
            let program = r.text()?;
            let arg_count = r.count(4)?;
            let mut args = Vec::with_capacity(arg_count);
            for _ in 0..arg_count {
                args.push(r.text()?);
            }
            let cwd = r.optional_text()?;
            let env_count = r.count(8)?;
            let mut env = Vec::with_capacity(env_count);
            for _ in 0..env_count {
                env.push((r.text()?, r.text()?));
            }
            let size = r.size()?;
            let window = r.u32()?;
            let nonce = r.optional_text()?.map(Nonce);
            HostMessage::Spawn(Spawn { session, program, args, cwd, env, size, window, nonce })
        }
        MSG_INPUT => HostMessage::Input { session: r.session()?, data: r.bytes()?.into() },
        MSG_RESIZE => HostMessage::Resize { session: r.session()?, size: r.size()? },
        MSG_SIGNAL => HostMessage::Signal {
            session: r.session()?,
            signal: match r.u8()? {
                1 => HostSignal::Hangup,
                2 => HostSignal::Kill,
                _ => return Err(r.malformed("unknown signal")),
            },
        },
        MSG_ACK => HostMessage::Ack { session: r.session()?, bytes: r.u32()? },
        MSG_TRANSLATE => HostMessage::Translate {
            request: r.u32()?,
            direction: match r.u8()? {
                1 => TranslateDirection::ToWsl,
                2 => TranslateDirection::ToWindows,
                _ => return Err(r.malformed("unknown translate direction")),
            },
            path: r.text()?,
        },
        MSG_SHUTDOWN => HostMessage::Shutdown,
        _ => return Err(HostChannelError::UnknownKind { kind }),
    })
}

fn read_event(kind: u8, r: &mut Reader<'_>) -> Result<HostEvent, HostChannelError> {
    Ok(match kind {
        EV_READY => HostEvent::Ready(Ready {
            version: r.handshake()?,
            arch: match r.u8()? {
                1 => HostArch::X86_64,
                2 => HostArch::Aarch64,
                _ => return Err(r.malformed("unknown architecture")),
            },
            hostname: r.text()?,
            uid: match r.u32()? {
                0 => return Err(HostChannelError::RootHost),
                uid => uid,
            },
            user: r.text()?,
            home: r.text()?,
            shell: r.text()?,
            automount_root: r.optional_text()?,
        }),
        EV_SPAWNED => HostEvent::Spawned { session: r.session()?, pid: r.u32()? },
        EV_OUTPUT => HostEvent::Output { session: r.session()?, data: r.bytes()?.into() },
        EV_INPUT_ACK => HostEvent::InputAck { session: r.session()?, bytes: r.u32()? },
        EV_EXITED => {
            let session = r.session()?;
            let tag = r.u8()?;
            let value = r.i32()?;
            let status = match tag {
                1 => ExitStatus::Code(value),
                2 => ExitStatus::Signaled(value),
                3 if value == 0 => ExitStatus::Unknown,
                _ => return Err(r.malformed("unknown exit status")),
            };
            HostEvent::Exited { session, status }
        }
        EV_CWD => HostEvent::Cwd { session: r.session()?, path: r.text()? },
        EV_TRANSLATED => HostEvent::Translated { request: r.u32()?, path: r.text()? },
        EV_ERROR => {
            let tag = r.u8()?;
            let id = r.u32()?;
            let scope = match tag {
                1 if id == 0 => ErrorScope::Channel,
                2 => ErrorScope::Session(ChannelSession(id)),
                3 => ErrorScope::Request(id),
                _ => return Err(r.malformed("unknown error scope")),
            };
            let code = match r.u8()? {
                1 => HostErrorCode::Protocol,
                2 => HostErrorCode::SpawnFailed,
                3 => HostErrorCode::UnknownSession,
                4 => HostErrorCode::TranslateFailed,
                5 => HostErrorCode::Io,
                6 => HostErrorCode::Internal,
                _ => return Err(r.malformed("unknown error code")),
            };
            HostEvent::Error { scope, code, message: r.text()? }
        }
        _ => return Err(HostChannelError::UnknownKind { kind }),
    })
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn hello() -> HostMessage {
        HostMessage::Hello { version: HOST_PROTOCOL_VERSION }
    }

    fn ready() -> HostEvent {
        HostEvent::Ready(Ready {
            version: HOST_PROTOCOL_VERSION,
            arch: HostArch::X86_64,
            hostname: "DESKTOP-1".into(),
            uid: 1000,
            user: "zoë".into(),
            home: "/home/zoë".into(),
            shell: "/usr/bin/zsh".into(),
            automount_root: Some("/mnt".into()),
        })
    }

    fn spawn() -> Spawn {
        Spawn {
            session: ChannelSession(7),
            program: "/bin/bash".into(),
            args: vec![
                "--init-file".into(),
                "/home/u/.local/share/console/x y.sh".into(),
                String::new(),
            ],
            cwd: Some("/home/u/src/文档".into()),
            env: vec![("TERM".into(), "xterm-256color".into()), ("EMPTY".into(), String::new())],
            size: TermSize { cols: 120, rows: 40, pixel_width: 1920, pixel_height: 1080 },
            window: 1 << 20,
            nonce: Some(Nonce("3f9a0c".into())),
        }
    }

    /// One of every message, with boundary values.
    fn all_messages() -> Vec<HostMessage> {
        let s = ChannelSession(u32::MAX);
        vec![
            hello(),
            HostMessage::Spawn(spawn()),
            HostMessage::Spawn(Spawn {
                session: ChannelSession(0),
                program: String::new(),
                args: Vec::new(),
                cwd: None,
                env: Vec::new(),
                size: TermSize { cols: 0, rows: 0, pixel_width: 0, pixel_height: 0 },
                window: 0,
                nonce: None,
            }),
            HostMessage::Input { session: s, data: (0..=255).collect::<Vec<u8>>().into() },
            HostMessage::Input { session: s, data: RawBytes::default() },
            HostMessage::Resize {
                session: s,
                size: TermSize { cols: u16::MAX, rows: 1, pixel_width: 0, pixel_height: u16::MAX },
            },
            HostMessage::Signal { session: s, signal: HostSignal::Hangup },
            HostMessage::Signal { session: s, signal: HostSignal::Kill },
            HostMessage::Ack { session: s, bytes: u32::MAX },
            HostMessage::Translate {
                request: 9,
                direction: TranslateDirection::ToWsl,
                path: "C:\\src\\app".into(),
            },
            HostMessage::Translate {
                request: u32::MAX,
                direction: TranslateDirection::ToWindows,
                path: "/home/u/a\nb".into(),
            },
            HostMessage::Shutdown,
        ]
    }

    /// One of every event, with boundary values.
    fn all_events() -> Vec<HostEvent> {
        let s = ChannelSession(3);
        vec![
            ready(),
            HostEvent::Ready(Ready {
                version: HOST_PROTOCOL_VERSION,
                arch: HostArch::Aarch64,
                hostname: String::new(),
                uid: u32::MAX,
                user: String::new(),
                home: String::new(),
                shell: String::new(),
                automount_root: None,
            }),
            HostEvent::Spawned { session: s, pid: 4242 },
            HostEvent::Output { session: s, data: (0..=255).rev().collect::<Vec<u8>>().into() },
            HostEvent::Output { session: s, data: b"\r\n\x1b[31m\xff\xfe\0\r\n".as_slice().into() },
            HostEvent::InputAck { session: s, bytes: 17 },
            HostEvent::Exited { session: s, status: ExitStatus::Code(0) },
            HostEvent::Exited { session: s, status: ExitStatus::Code(-1) },
            HostEvent::Exited { session: s, status: ExitStatus::Signaled(9) },
            HostEvent::Exited { session: s, status: ExitStatus::Unknown },
            HostEvent::Cwd { session: s, path: "/home/u/src".into() },
            HostEvent::Translated { request: 9, path: "/mnt/c/src/app".into() },
            HostEvent::Error {
                scope: ErrorScope::Channel,
                code: HostErrorCode::Protocol,
                message: "bad frame".into(),
            },
            HostEvent::Error {
                scope: ErrorScope::Session(s),
                code: HostErrorCode::SpawnFailed,
                message: "execve: No such file or directory".into(),
            },
            HostEvent::Error {
                scope: ErrorScope::Session(s),
                code: HostErrorCode::UnknownSession,
                message: String::new(),
            },
            HostEvent::Error {
                scope: ErrorScope::Request(9),
                code: HostErrorCode::TranslateFailed,
                message: "no mount".into(),
            },
            HostEvent::Error {
                scope: ErrorScope::Session(s),
                code: HostErrorCode::Io,
                message: "EIO".into(),
            },
            HostEvent::Error {
                scope: ErrorScope::Channel,
                code: HostErrorCode::Internal,
                message: "\u{1b}]0;x\u{7}".into(),
            },
        ]
    }

    fn encode_messages(messages: &[HostMessage]) -> Vec<u8> {
        let codec = HostCodec::new();
        let mut wire = Vec::new();
        for message in messages {
            codec.encode_message(message, &mut wire).unwrap();
        }
        wire
    }

    fn encode_events(events: &[HostEvent]) -> Vec<u8> {
        let codec = HostCodec::new();
        let mut wire = Vec::new();
        for event in events {
            codec.encode_event(event, &mut wire).unwrap();
        }
        wire
    }

    /// The events after `Ready`, which may only come first.
    fn later_events() -> Vec<HostEvent> {
        all_events().into_iter().filter(|event| !matches!(event, HostEvent::Ready(_))).collect()
    }

    fn later_messages() -> Vec<HostMessage> {
        all_messages().into_iter().filter(|m| !matches!(m, HostMessage::Hello { .. })).collect()
    }

    fn drain_events(codec: &mut HostCodec) -> Vec<HostEvent> {
        std::iter::from_fn(|| codec.decode_event().unwrap()).collect()
    }

    fn drain_messages(codec: &mut HostCodec) -> Vec<HostMessage> {
        std::iter::from_fn(|| codec.decode_message().unwrap()).collect()
    }

    /// A frame with an arbitrary payload.
    fn frame(payload: &[u8]) -> Vec<u8> {
        let mut wire = u32::try_from(payload.len()).unwrap().to_be_bytes().to_vec();
        wire.extend_from_slice(payload);
        wire
    }

    #[test]
    fn every_message_round_trips() {
        let mut expected = vec![hello()];
        expected.extend(later_messages());
        let mut codec = HostCodec::new();
        codec.feed(&encode_messages(&expected)).unwrap();
        assert_eq!(drain_messages(&mut codec), expected);
        assert_eq!(codec.buffered(), 0);
        assert_eq!(codec.finish(), Ok(()));
    }

    #[test]
    fn every_event_round_trips() {
        for first in all_events().into_iter().filter(|e| matches!(e, HostEvent::Ready(_))) {
            let mut expected = vec![first];
            expected.extend(later_events());
            let mut codec = HostCodec::new();
            codec.feed(&encode_events(&expected)).unwrap();
            assert_eq!(drain_events(&mut codec), expected);
            assert_eq!(codec.finish(), Ok(()));
        }
    }

    #[test]
    fn the_wire_format_is_fixed() {
        // Byte-exact fixtures: the host binary is built separately and must agree.
        assert_eq!(
            encode_messages(&[hello()]),
            [0, 0, 0, 9, 0x01, b'C', b'N', b'S', b'H', 0, 0, 0, 1]
        );
        assert_eq!(encode_messages(&[HostMessage::Shutdown]), [0, 0, 0, 1, 0x08]);
        assert_eq!(
            encode_messages(&[HostMessage::Ack { session: ChannelSession(2), bytes: 0x0102_0304 }]),
            [0, 0, 0, 9, 0x06, 0, 0, 0, 2, 1, 2, 3, 4]
        );
        assert_eq!(
            encode_messages(&[HostMessage::Input {
                session: ChannelSession(1),
                data: b"\r\n".as_slice().into()
            }]),
            [0, 0, 0, 11, 0x03, 0, 0, 0, 1, 0, 0, 0, 2, b'\r', b'\n']
        );
        assert_eq!(
            encode_events(&[HostEvent::Output {
                session: ChannelSession(0x0A0B_0C0D),
                data: vec![0xff, 0x00].into()
            }]),
            [0, 0, 0, 11, 0x83, 0x0A, 0x0B, 0x0C, 0x0D, 0, 0, 0, 2, 0xff, 0x00]
        );
        assert_eq!(
            encode_events(&[HostEvent::Exited {
                session: ChannelSession(1),
                status: ExitStatus::Code(-2)
            }]),
            [0, 0, 0, 10, 0x85, 0, 0, 0, 1, 1, 0xff, 0xff, 0xff, 0xfe]
        );
    }

    #[test]
    fn output_bytes_are_relayed_unchanged() {
        // Every byte value, CR LF pairs, invalid UTF-8, escape sequences: nothing is touched.
        let mut data: Vec<u8> = (0..=255).collect();
        data.extend_from_slice(b"\r\n\n\r\x1b]133;A\x07\xc3\x28\xed\xa0\x80");
        let event = HostEvent::Output { session: ChannelSession(1), data: data.clone().into() };
        let wire = encode_events(&[ready(), event]);
        // The payload appears verbatim on the wire.
        assert!(wire.windows(data.len()).any(|window| window == data));
        let mut codec = HostCodec::new();
        codec.feed(&wire).unwrap();
        let events = drain_events(&mut codec);
        let HostEvent::Output { data: decoded, .. } = &events[1] else { panic!("{events:?}") };
        assert_eq!(decoded.0, data);
    }

    #[test]
    fn payloads_and_the_nonce_do_not_appear_in_debug_output() {
        let secret = "hunter2-hunter2";
        let texts = [
            format!(
                "{:?}",
                HostMessage::Input { session: ChannelSession(1), data: secret.as_bytes().into() }
            ),
            format!(
                "{:?}",
                HostEvent::Output { session: ChannelSession(1), data: secret.as_bytes().into() }
            ),
            format!(
                "{:?}",
                HostMessage::Spawn(Spawn { nonce: Some(Nonce(secret.into())), ..spawn() })
            ),
            // Environment values may carry the CROP token: names only.
            format!(
                "{:?}",
                HostMessage::Spawn(Spawn {
                    env: vec![
                        ("CONSOLE_CROP_TOKEN".into(), secret.into()),
                        ("TERM".into(), "xterm-256color".into()),
                    ],
                    ..spawn()
                })
            ),
        ];
        for text in &texts {
            assert!(!text.contains("hunter2"), "{text}");
            assert!(!text.contains("104, 117"), "{text}");
        }
        assert!(texts[3].contains(r#"env_names: ["CONSOLE_CROP_TOKEN", "TERM"]"#), "{}", texts[3]);
        assert!(!texts[3].contains("xterm-256color"), "{}", texts[3]);
        assert!(texts[2].contains("Nonce(<redacted>)"), "{}", texts[2]);
        assert_eq!(format!("{:?}", RawBytes(vec![1, 2, 3])), "RawBytes(3 bytes)");
    }

    #[test]
    fn an_oversized_frame_is_rejected_from_its_header() {
        let mut codec = HostCodec::with_max_frame_len(64);
        // Only the four header bytes arrive; the declared payload never does.
        codec.feed(&65u32.to_be_bytes()).unwrap();
        let error = HostChannelError::FrameTooLarge { len: 65, max: 64 };
        assert_eq!(codec.decode_event(), Err(error.clone()));
        // The codec stays failed: it refuses further input and buffers none of it.
        assert_eq!(codec.buffered(), 0);
        assert_eq!(codec.feed(&encode_events(&[ready()])), Err(error.clone()));
        assert_eq!(codec.feed(&[0; 4096]), Err(error.clone()));
        assert_eq!(codec.buffered(), 0);
        assert!(codec.received.is_empty());
        assert_eq!(codec.decode_event(), Err(error.clone()));
        assert_eq!(codec.finish(), Err(error));

        // A frame exactly at the limit is accepted.
        let mut codec = HostCodec::with_max_frame_len(9);
        codec
            .feed(&encode_messages(&[
                hello(),
                HostMessage::Ack { session: ChannelSession(1), bytes: 1 },
            ]))
            .unwrap();
        assert_eq!(drain_messages(&mut codec).len(), 2);

        // What `wsl.exe` prints when it fails (UTF-16 text) is refused at once.
        let mut codec = HostCodec::new();
        codec.feed(&[b'T', 0, b'h', 0, b'e', 0]).unwrap();
        assert_eq!(
            codec.decode_event(),
            Err(HostChannelError::FrameTooLarge { len: 0x5400_6800, max: DEFAULT_MAX_FRAME_LEN })
        );
    }

    #[test]
    fn encoding_refuses_a_frame_over_the_limit_and_leaves_the_buffer_alone() {
        let codec = HostCodec::with_max_frame_len(32);
        let mut out = vec![0xAA, 0xBB];
        let big = HostEvent::Output { session: ChannelSession(1), data: vec![0; 24].into() };
        // 1 kind + 4 session + 4 length + 24 data = 33.
        assert_eq!(
            codec.encode_event(&big, &mut out),
            Err(HostChannelError::FrameTooLarge { len: 33, max: 32 })
        );
        assert_eq!(out, [0xAA, 0xBB]);
        let fits = HostEvent::Output { session: ChannelSession(1), data: vec![0; 23].into() };
        assert_eq!(codec.encode_event(&fits, &mut out), Ok(()));
        assert_eq!(out.len(), 2 + HEADER_LEN + 32);
        assert_eq!(HostCodec::with_max_frame_len(usize::MAX).max_frame_len(), u32::MAX as usize);
    }

    #[test]
    fn a_truncated_frame_waits_for_more_and_is_an_error_at_end_of_stream() {
        let wire =
            encode_events(&[ready(), HostEvent::Spawned { session: ChannelSession(1), pid: 2 }]);
        for cut in 1..wire.len() {
            let mut codec = HostCodec::new();
            codec.feed(&wire[..cut]).unwrap();
            let decoded = drain_events(&mut codec);
            assert!(decoded.len() < 2, "cut at {cut}");
            let buffered = codec.buffered();
            if buffered == 0 {
                // The cut fell exactly between the two frames.
                assert_eq!(codec.finish(), Ok(()));
            } else {
                assert_eq!(
                    codec.finish(),
                    Err(HostChannelError::Truncated { buffered }),
                    "cut at {cut}"
                );
            }
            // The rest completes the stream.
            codec.feed(&wire[cut..]).unwrap();
            assert_eq!(decoded.len() + drain_events(&mut codec).len(), 2);
            assert_eq!(codec.finish(), Ok(()));
        }
    }

    #[test]
    fn a_payload_shorter_or_longer_than_its_fields_is_malformed() {
        let wire =
            encode_events(&[HostEvent::Cwd { session: ChannelSession(1), path: "/home".into() }]);
        let payload = &wire[HEADER_LEN..];
        for len in 1..payload.len() {
            let mut codec = HostCodec::new();
            codec.feed(&encode_events(&[ready()])).unwrap();
            codec.feed(&frame(&payload[..len])).unwrap();
            assert_eq!(codec.decode_event(), Ok(Some(ready())));
            assert_eq!(
                codec.decode_event(),
                Err(HostChannelError::Malformed {
                    kind: EV_CWD,
                    what: "the payload is shorter than its fields"
                }),
                "payload cut to {len}"
            );
        }
        let mut long = payload.to_vec();
        long.push(0);
        let mut codec = HostCodec::new();
        codec.feed(&encode_events(&[ready()])).unwrap();
        codec.feed(&frame(&long)).unwrap();
        codec.decode_event().unwrap();
        assert_eq!(
            codec.decode_event(),
            Err(HostChannelError::Malformed { kind: EV_CWD, what: "bytes after the last field" })
        );
    }

    #[test]
    fn invalid_field_values_are_malformed() {
        let cases: [(&[u8], &str); 8] = [
            (&[EV_CWD, 0, 0, 0, 1, 0, 0, 0, 2, 0xff, 0xfe], "a text field is not UTF-8"),
            (&[EV_EXITED, 0, 0, 0, 1, 4, 0, 0, 0, 0], "unknown exit status"),
            (&[EV_EXITED, 0, 0, 0, 1, 3, 0, 0, 0, 1], "unknown exit status"),
            (&[EV_ERROR, 9, 0, 0, 0, 0, 1, 0, 0, 0, 0], "unknown error scope"),
            (&[EV_ERROR, 1, 0, 0, 0, 5, 1, 0, 0, 0, 0], "unknown error scope"),
            (&[EV_ERROR, 1, 0, 0, 0, 0, 7, 0, 0, 0, 0], "unknown error code"),
            (&[EV_ERROR, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0], "unknown error code"),
            (
                &[EV_TRANSLATED, 0, 0, 0, 1, 0xff, 0xff, 0xff, 0xff],
                "the payload is shorter than its fields",
            ),
        ];
        for (payload, what) in cases {
            let mut codec = HostCodec::new();
            codec.feed(&encode_events(&[ready()])).unwrap();
            codec.feed(&frame(payload)).unwrap();
            codec.decode_event().unwrap();
            assert_eq!(
                codec.decode_event(),
                Err(HostChannelError::Malformed { kind: payload[0], what }),
                "{payload:?}"
            );
        }

        let cases: [(&[u8], &str); 4] = [
            (&[MSG_SIGNAL, 0, 0, 0, 1, 3], "unknown signal"),
            (&[MSG_TRANSLATE, 0, 0, 0, 1, 0, 0, 0, 0, 0], "unknown translate direction"),
            // A spawn whose argument count claims more items than the payload can hold.
            (
                &[MSG_SPAWN, 0, 0, 0, 1, 0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff],
                "a list is longer than the payload",
            ),
            (
                &[MSG_SPAWN, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 2],
                "an optional flag is neither 0 nor 1",
            ),
        ];
        for (payload, what) in cases {
            let mut codec = HostCodec::new();
            codec.feed(&encode_messages(&[hello()])).unwrap();
            codec.feed(&frame(payload)).unwrap();
            codec.decode_message().unwrap();
            assert_eq!(
                codec.decode_message(),
                Err(HostChannelError::Malformed { kind: payload[0], what }),
                "{payload:?}"
            );
        }
    }

    #[test]
    fn an_unknown_kind_is_an_error() {
        for kind in [0x00, 0x09, 0x7f, 0x80, 0x89, 0xff, MSG_INPUT, MSG_SHUTDOWN] {
            let mut codec = HostCodec::new();
            codec.feed(&encode_events(&[ready()])).unwrap();
            codec.feed(&frame(&[kind, 0, 0, 0, 0])).unwrap();
            codec.decode_event().unwrap();
            assert_eq!(
                codec.decode_event(),
                Err(HostChannelError::UnknownKind { kind }),
                "{kind:#x}"
            );
        }
        // The host's decoder refuses events in the same way.
        let mut codec = HostCodec::new();
        codec.feed(&encode_messages(&[hello()])).unwrap();
        codec.feed(&frame(&[EV_OUTPUT, 0, 0, 0, 0])).unwrap();
        codec.decode_message().unwrap();
        assert_eq!(codec.decode_message(), Err(HostChannelError::UnknownKind { kind: EV_OUTPUT }));
        // A frame without a kind.
        let mut codec = HostCodec::new();
        codec.feed(&[0, 0, 0, 0]).unwrap();
        assert_eq!(codec.decode_event(), Err(HostChannelError::EmptyFrame));
    }

    #[test]
    fn a_version_mismatch_in_the_handshake_is_an_error() {
        for theirs in [0, HOST_PROTOCOL_VERSION + 1, u32::MAX] {
            let mismatch =
                HostChannelError::VersionMismatch { ours: HOST_PROTOCOL_VERSION, theirs };

            // Host side: the daemon's Hello.
            let mut codec = HostCodec::new();
            codec.feed(&encode_messages(&[HostMessage::Hello { version: theirs }])).unwrap();
            assert_eq!(codec.decode_message(), Err(mismatch.clone()));

            // Daemon side: the host's Ready. Another revision may lay out the rest of the frame
            // differently, so the version is judged before anything else is read.
            let HostEvent::Ready(base) = ready() else { unreachable!() };
            let mut codec = HostCodec::new();
            codec
                .feed(&encode_events(&[HostEvent::Ready(Ready { version: theirs, ..base })]))
                .unwrap();
            assert_eq!(codec.decode_event(), Err(mismatch.clone()));
            let mut payload = vec![EV_READY];
            payload.extend_from_slice(&HOST_MAGIC.to_be_bytes());
            payload.extend_from_slice(&theirs.to_be_bytes());
            payload.extend_from_slice(b"a layout this build does not know");
            let mut codec = HostCodec::new();
            codec.feed(&frame(&payload)).unwrap();
            assert_eq!(codec.decode_event(), Err(mismatch));
        }
    }

    #[test]
    fn a_handshake_with_the_wrong_magic_is_not_a_console_host() {
        let mut payload = vec![EV_READY];
        payload.extend_from_slice(b"WSL!");
        payload.extend_from_slice(&HOST_PROTOCOL_VERSION.to_be_bytes());
        let mut codec = HostCodec::new();
        codec.feed(&frame(&payload)).unwrap();
        assert_eq!(codec.decode_event(), Err(HostChannelError::BadMagic { found: 0x5753_4C21 }));
    }

    #[test]
    fn a_host_that_runs_as_root_is_refused_at_the_handshake() {
        // Spec §6.8 "never as root". The install plan refuses root before the host starts; this
        // is the last check, on what the host itself reports.
        let HostEvent::Ready(base) = ready() else { unreachable!() };
        let mut codec = HostCodec::new();
        codec.feed(&encode_events(&[HostEvent::Ready(Ready { uid: 0, ..base })])).unwrap();
        assert_eq!(codec.decode_event(), Err(HostChannelError::RootHost));
        // The channel is dead: nothing the host sends afterwards is accepted.
        let later = encode_events(&[HostEvent::Spawned { session: ChannelSession(1), pid: 2 }]);
        assert_eq!(codec.feed(&later), Err(HostChannelError::RootHost));
        assert_eq!(codec.decode_event(), Err(HostChannelError::RootHost));
    }

    #[test]
    fn the_handshake_comes_first_and_only_once() {
        let mut codec = HostCodec::new();
        codec
            .feed(&encode_events(&[HostEvent::Spawned { session: ChannelSession(1), pid: 2 }]))
            .unwrap();
        assert_eq!(
            codec.decode_event(),
            Err(HostChannelError::HandshakeExpected { kind: EV_SPAWNED })
        );

        let mut codec = HostCodec::new();
        codec.feed(&encode_messages(&[HostMessage::Shutdown])).unwrap();
        assert_eq!(
            codec.decode_message(),
            Err(HostChannelError::HandshakeExpected { kind: MSG_SHUTDOWN })
        );

        let mut codec = HostCodec::new();
        codec.feed(&encode_events(&[ready(), ready()])).unwrap();
        assert_eq!(codec.decode_event(), Ok(Some(ready())));
        assert_eq!(codec.decode_event(), Err(HostChannelError::DuplicateHandshake));

        let mut codec = HostCodec::new();
        codec.feed(&encode_messages(&[hello(), hello()])).unwrap();
        assert_eq!(codec.decode_message(), Ok(Some(hello())));
        assert_eq!(codec.decode_message(), Err(HostChannelError::DuplicateHandshake));
    }

    #[test]
    fn the_receive_buffer_does_not_grow_with_the_stream() {
        let mut codec = HostCodec::new();
        codec.feed(&encode_events(&[ready()])).unwrap();
        assert_eq!(drain_events(&mut codec).len(), 1);
        let chunk = encode_events(&[HostEvent::Output {
            session: ChannelSession(1),
            data: vec![0x55; 1000].into(),
        }]);
        // Feed frames in pieces that never line up with frame boundaries.
        let stream: Vec<u8> = chunk.iter().copied().cycle().take(chunk.len() * 500).collect();
        let mut decoded = 0;
        for piece in stream.chunks(777) {
            codec.feed(piece).unwrap();
            decoded += drain_events(&mut codec).len();
            assert!(codec.received.len() <= 2 * (chunk.len() + 777), "{}", codec.received.len());
        }
        assert_eq!(decoded, 500);
        assert_eq!(codec.finish(), Ok(()));
    }

    fn arb_text() -> impl Strategy<Value = String> {
        "\\PC{0,12}"
    }

    fn arb_size() -> impl Strategy<Value = TermSize> {
        any::<(u16, u16, u16, u16)>().prop_map(|(cols, rows, pixel_width, pixel_height)| TermSize {
            cols,
            rows,
            pixel_width,
            pixel_height,
        })
    }

    fn arb_data() -> impl Strategy<Value = RawBytes> {
        proptest::collection::vec(any::<u8>(), 0..200).prop_map(RawBytes)
    }

    fn arb_message() -> impl Strategy<Value = HostMessage> {
        let session = any::<u32>().prop_map(ChannelSession);
        prop_oneof![
            (
                session.clone(),
                arb_text(),
                proptest::collection::vec(arb_text(), 0..4),
                proptest::option::of(arb_text()),
                proptest::collection::vec((arb_text(), arb_text()), 0..4),
                arb_size(),
                any::<u32>(),
                proptest::option::of(arb_text()),
            )
                .prop_map(|(session, program, args, cwd, env, size, window, nonce)| {
                    HostMessage::Spawn(Spawn {
                        session,
                        program,
                        args,
                        cwd,
                        env,
                        size,
                        window,
                        nonce: nonce.map(Nonce),
                    })
                }),
            (session.clone(), arb_data())
                .prop_map(|(session, data)| HostMessage::Input { session, data }),
            (session.clone(), arb_size())
                .prop_map(|(session, size)| HostMessage::Resize { session, size }),
            (session.clone(), any::<bool>()).prop_map(|(session, kill)| HostMessage::Signal {
                session,
                signal: if kill { HostSignal::Kill } else { HostSignal::Hangup },
            }),
            (session, any::<u32>())
                .prop_map(|(session, bytes)| HostMessage::Ack { session, bytes }),
            (any::<u32>(), any::<bool>(), arb_text()).prop_map(|(request, to_wsl, path)| {
                HostMessage::Translate {
                    request,
                    direction: if to_wsl {
                        TranslateDirection::ToWsl
                    } else {
                        TranslateDirection::ToWindows
                    },
                    path,
                }
            }),
            Just(HostMessage::Shutdown),
        ]
    }

    fn arb_event() -> impl Strategy<Value = HostEvent> {
        let session = any::<u32>().prop_map(ChannelSession);
        let status = prop_oneof![
            any::<i32>().prop_map(ExitStatus::Code),
            any::<i32>().prop_map(ExitStatus::Signaled),
            Just(ExitStatus::Unknown),
        ];
        let scope = prop_oneof![
            Just(ErrorScope::Channel),
            any::<u32>().prop_map(|id| ErrorScope::Session(ChannelSession(id))),
            any::<u32>().prop_map(ErrorScope::Request),
        ];
        let code = prop_oneof![
            Just(HostErrorCode::Protocol),
            Just(HostErrorCode::SpawnFailed),
            Just(HostErrorCode::UnknownSession),
            Just(HostErrorCode::TranslateFailed),
            Just(HostErrorCode::Io),
            Just(HostErrorCode::Internal),
        ];
        prop_oneof![
            (session.clone(), any::<u32>())
                .prop_map(|(session, pid)| HostEvent::Spawned { session, pid }),
            (session.clone(), arb_data())
                .prop_map(|(session, data)| HostEvent::Output { session, data }),
            (session.clone(), any::<u32>())
                .prop_map(|(session, bytes)| HostEvent::InputAck { session, bytes }),
            (session.clone(), status)
                .prop_map(|(session, status)| HostEvent::Exited { session, status }),
            (session, arb_text()).prop_map(|(session, path)| HostEvent::Cwd { session, path }),
            (any::<u32>(), arb_text())
                .prop_map(|(request, path)| HostEvent::Translated { request, path }),
            (scope, code, arb_text()).prop_map(|(scope, code, message)| HostEvent::Error {
                scope,
                code,
                message
            }),
        ]
    }

    /// Splits `wire` at the given relative positions and feeds the pieces one by one.
    fn feed_in_pieces<T>(
        wire: &[u8],
        cuts: &[prop::sample::Index],
        mut drain: impl FnMut(&mut HostCodec) -> Vec<T>,
    ) -> (Vec<T>, HostCodec) {
        let mut positions: Vec<usize> = cuts.iter().map(|cut| cut.index(wire.len() + 1)).collect();
        positions.push(wire.len());
        positions.sort_unstable();
        let mut codec = HostCodec::new();
        let mut decoded = Vec::new();
        let mut start = 0;
        for end in positions {
            codec.feed(&wire[start..end]).unwrap();
            decoded.extend(drain(&mut codec));
            start = end;
        }
        (decoded, codec)
    }

    proptest! {
        /// Required test 5: any sequence of events, split anywhere, decodes to itself.
        #[test]
        fn events_survive_arbitrary_splits(
            events in proptest::collection::vec(arb_event(), 0..12),
            cuts in proptest::collection::vec(any::<prop::sample::Index>(), 0..24),
        ) {
            let mut expected = vec![ready()];
            expected.extend(events);
            let wire = encode_events(&expected);
            let (decoded, codec) = feed_in_pieces(&wire, &cuts, drain_events);
            prop_assert_eq!(decoded, expected);
            prop_assert_eq!(codec.finish(), Ok(()));
        }

        #[test]
        fn messages_survive_arbitrary_splits(
            messages in proptest::collection::vec(arb_message(), 0..12),
            cuts in proptest::collection::vec(any::<prop::sample::Index>(), 0..24),
        ) {
            let mut expected = vec![hello()];
            expected.extend(messages);
            let wire = encode_messages(&expected);
            let (decoded, codec) = feed_in_pieces(&wire, &cuts, drain_messages);
            prop_assert_eq!(decoded, expected);
            prop_assert_eq!(codec.finish(), Ok(()));
        }

        /// Arbitrary bytes never panic and never make the codec buffer more than it was fed;
        /// once it fails it keeps failing with the same error.
        #[test]
        fn arbitrary_bytes_are_decoded_or_refused(
            bytes in proptest::collection::vec(any::<u8>(), 0..300),
            after_handshake in any::<bool>(),
        ) {
            let mut codec = HostCodec::with_max_frame_len(128);
            if after_handshake {
                codec.feed(&encode_events(&[ready()])).unwrap();
                prop_assert!(codec.decode_event().unwrap().is_some());
            }
            codec.feed(&bytes).unwrap();
            loop {
                match codec.decode_event() {
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        prop_assert!(codec.buffered() <= bytes.len());
                        break;
                    }
                    Err(error) => {
                        prop_assert_eq!(codec.decode_event(), Err(error.clone()));
                        prop_assert_eq!(codec.finish(), Err(error));
                        prop_assert_eq!(codec.buffered(), 0);
                        break;
                    }
                }
            }
        }
    }
}

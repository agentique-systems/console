//! Protocol A-1: the channel between a session host and its `console-wsl-agent` (spec §6.10,
//! §7.1 "Session host ↔ WSL agent", §12.1, D-12; ADR-116).
//!
//! The session host starts the agent with `wsl.exe --distribution <name> --exec <agent>` and
//! talks to it over that process's standard streams: nothing listens, and the only peer is the
//! process that started the agent. Host and agent always ship as one build, so A-1 has one
//! version per build; a mismatch is refused, never negotiated down.
//!
//! # Stream
//!
//! Each direction starts with an 8-byte preamble ([`AGENT_PREAMBLE`] from the agent,
//! [`HOST_PREAMBLE`] from the host), so that anything else on the stream (a message `wsl.exe`
//! prints, a text-mode translation of line ends) is recognised before a frame is read. Then
//! frames follow:
//!
//! ```text
//! frame   = length:u32le  type:u8  payload        length = 1 + payload length, ≤ MAX_FRAME
//! u16/u32/i32/u64 little-endian; bytes = length:u32le data; list = count:u32le items
//! option  = 0 | 1 value
//! ```
//!
//! # What it carries
//!
//! | Agent → host ([`ToHost`]) | Host → agent ([`ToAgent`]) |
//! |---|---|
//! | `Hello` (versions, the agent's build ID, its user, the user's shell from `/etc/passwd`, its environment, the kernel channel's descriptors, where the integration files go, the CROP socket) or `Refused` | `Spawn` (argv, environment, working directory, size, files, channel, expected user, CROP token) |
//! | `Spawned` / `SpawnFailed` | `PtyInput`, `ChannelInput`, `CloseChannel` |
//! | `PtyOutput`, `PtyEnd`, `ChannelOutput`, `ChannelEnd` | `Resize`, `Signal` (interrupt, terminate, kill) |
//! | `Exited` (the kernel's exit status) | `Credit` |
//! | `Credit` | `CropData`, `CropClose` |
//! | `CropOpen`, `CropData`, `CropClose` | `Translate` (a path, through `wslpath`) |
//! | `Translated` | |
//!
//! # Flow control
//!
//! Every data stream is credited separately, so that a flood on one never holds up another (a
//! kernel that floods its terminal still delivers its kernel channel lines, spec §6.5). The
//! sender of a stream may have at most the stream's window in flight ([`Stream::window`]);
//! the receiver returns credit with `Credit` once it has taken the bytes, and treats data beyond
//! the window as a protocol error. Windows are constants of this module, so both sides know
//! them from the start and no credit is granted up front. A fast producer inside the
//! distribution therefore blocks in the operating system once the window is used up: neither
//! the agent's nor the host's memory grows ([`CreditWindow`], [`Inflow`]).
//!
//! # Robustness
//!
//! Every length, count, and buffer is bounded by the constants below. A frame that breaks a
//! bound, is truncated, has an unknown type, or has bytes left over is an [`A1Error`]: the
//! session ends with an error. Nothing in this module panics on input.

use std::io::{self, Read, Write};

use console_domain::ExitStatus;

/// The first 8 bytes the agent writes. The high first byte and the `\r\n` and `\x1a`
/// catch a stream that is not binary-transparent.
pub const AGENT_PREAMBLE: [u8; 8] = *b"\x89A-1\r\n\x1a\n";

/// The first 8 bytes the host writes.
pub const HOST_PREAMBLE: [u8; 8] = *b"\x8aA-1\r\n\x1a\n";

/// The A-1 revision of this build. Host and agent ship together; the host refuses an agent of
/// another revision.
pub const VERSION: u16 = 1;

/// Largest frame: type and payload (the length prefix not counted).
pub const MAX_FRAME: usize = 1024 * 1024 + 4096;

/// Largest data payload of one frame (`PtyOutput`, `PtyInput`, `ChannelOutput`,
/// `ChannelInput`, `CropData`).
pub const MAX_DATA: usize = 64 * 1024;

/// Largest path, program, argument, user name, or environment variable name.
pub const MAX_TEXT: usize = 4096;

/// Largest environment variable value.
pub const MAX_ENV_VALUE: usize = 128 * 1024;

/// Most arguments of a `Spawn`.
pub const MAX_ARGS: usize = 1024;

/// Most environment variables of a `Hello` or `Spawn`.
pub const MAX_ENV: usize = 4096;

/// Most files of a `Spawn`.
pub const MAX_FILES: usize = 32;

/// Largest file of a `Spawn`.
pub const MAX_FILE: usize = 256 * 1024;

/// Largest agent build ID.
pub const MAX_BUILD: usize = 128;

/// Shortest and longest CROP token.
pub const TOKEN_LEN: std::ops::RangeInclusive<usize> = 16..=128;

/// Most CROP connections the agent relays at a time. A connection counts from the agent's
/// `CropOpen` until the host's `CropClose` for it, so a producer that opens and closes
/// connections in a loop cannot queue events at the host without bound.
pub const MAX_CROP_CONNECTIONS: usize = 16;

/// Most path translations in flight (spec §13.4; host.md "Paths and links": 16 per connection).
pub const MAX_TRANSLATIONS: usize = 16;

/// Largest terminal dimension (`console_pty::PtySize::MAX`).
pub const MAX_CELLS: u16 = 32_767;

/// Terminal output the agent may send before the host returns credit.
pub const PTY_OUTPUT_WINDOW: u32 = 256 * 1024;

/// Terminal input the host may send before the agent returns credit.
pub const PTY_INPUT_WINDOW: u32 = 64 * 1024;

/// Kernel channel bytes in flight, each way.
pub const CHANNEL_WINDOW: u32 = 64 * 1024;

/// CROP bytes in flight per connection, each way.
pub const CROP_WINDOW: u32 = 64 * 1024;

/// Why a stream or frame was refused.
#[derive(Debug, thiserror::Error)]
pub enum A1Error {
    /// Reading or writing the stream failed.
    #[error("the agent stream failed: {0}")]
    Io(#[from] io::Error),
    /// The stream did not start with the expected preamble.
    #[error("the stream did not start with the A-1 preamble")]
    BadPreamble,
    /// The stream ended inside a frame or a preamble.
    #[error("the stream ended inside a frame")]
    Truncated,
    /// A frame is longer than [`MAX_FRAME`].
    #[error("a frame of {0} bytes is over the limit")]
    TooLarge(usize),
    /// A frame type that this direction does not have.
    #[error("unknown frame type {0:#04x}")]
    UnknownType(u8),
    /// A frame does not decode: a field is cut short, a value is out of range, or bytes are
    /// left over.
    #[error("malformed frame: {0}")]
    Malformed(&'static str),
    /// A value is over one of this module's bounds.
    #[error("over the limit: {0}")]
    Limit(&'static str),
    /// The peer broke the protocol's rules (data beyond a window, a message out of order).
    #[error("protocol violation: {0}")]
    Violation(&'static str),
}

/// An environment as Linux has it: names and values as bytes, in order.
pub type EnvVars = Vec<(Vec<u8>, Vec<u8>)>;

/// A credited data stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Stream {
    /// The terminal: output from the agent, input from the host.
    Pty,
    /// The kernel channel, both ways.
    Channel,
    /// One CROP producer connection, both ways.
    Crop(u32),
}

impl Stream {
    /// The window of this stream for data sent **to the host** (`to_host`) or to the agent.
    #[must_use]
    pub const fn window(self, to_host: bool) -> u32 {
        match (self, to_host) {
            (Stream::Pty, true) => PTY_OUTPUT_WINDOW,
            (Stream::Pty, false) => PTY_INPUT_WINDOW,
            (Stream::Channel, _) => CHANNEL_WINDOW,
            (Stream::Crop(_), _) => CROP_WINDOW,
        }
    }
}

/// A signal for the kernel (spec §6.7, WSL2 row).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Signal {
    /// Ctrl-C through the terminal: the line discipline interrupts the foreground process
    /// group.
    Interrupt,
    /// `SIGHUP` to the kernel's process group.
    Terminate,
    /// `SIGKILL` to the kernel's process group.
    Kill,
}

/// Why the agent will not serve.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Refusal {
    /// It runs as root (effective user ID 0), which it never does (spec §6.10).
    Root,
    /// Its user has no entry in `/etc/passwd`.
    NoUser,
}

/// Why a `Spawn` failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpawnFailure {
    /// The program does not exist in the distribution.
    ProgramNotFound,
    /// The working directory does not exist.
    CwdNotFound,
    /// The distribution refused to start the program.
    AccessDenied,
    /// The agent runs as another user than the `Spawn` names.
    WrongUser,
    /// The request cannot be carried out (a file outside the integration directory, a channel
    /// the agent does not have).
    BadRequest,
    /// Anything else.
    Other,
}

/// Which way a path is translated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    /// A Windows path to its form in the distribution (`wslpath -u`).
    ToLinux,
    /// A path in the distribution to its Windows form (`wslpath -w`).
    ToWindows,
}

/// The answer to a `Translate`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Translation {
    /// The translated path.
    Path(Vec<u8>),
    /// `wslpath` found no form for it.
    None,
    /// `wslpath` could not be run, or did not answer in time.
    Failed,
}

/// The pipe ends the kernel's shell inherits, as it names them (decimal descriptor numbers;
/// `console_kernel::ChannelNames`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ChannelFds {
    /// The read end of the pipe the host writes into.
    pub from_host: u32,
    /// The write end of the pipe the host reads from.
    pub to_host: u32,
}

/// The agent's first message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hello {
    /// The A-1 revision ([`VERSION`]).
    pub version: u16,
    /// The agent's own build ID ([`build_id`]): at most [`MAX_BUILD`] bytes of printable ASCII
    /// (anything else is malformed), so that the host can log one that is not its own.
    pub build: String,
    /// Its effective user ID (never 0).
    pub uid: u32,
    /// Its user name, from `/etc/passwd`.
    pub user: Vec<u8>,
    /// The user's home directory, from `/etc/passwd`.
    pub home: Vec<u8>,
    /// The user's default shell, from `/etc/passwd` (spec §6.10).
    pub shell: Vec<u8>,
    /// The agent's environment as the distribution gave it: the base of the kernel's
    /// environment (spec §6.7 "WSL2: the distribution's own login environment").
    pub env: Vec<(Vec<u8>, Vec<u8>)>,
    /// The kernel channel's ends, if the agent made them.
    pub channel: Option<ChannelFds>,
    /// The private directory the `Spawn`'s files go into: absolute, ending in `/`. `None`: the
    /// agent has none, and a `Spawn` with files fails.
    pub files_dir: Option<Vec<u8>>,
    /// The CROP socket the agent serves (spec §9.1), if it could make one safely (ADR-115).
    pub crop_endpoint: Option<Vec<u8>>,
    /// Why the agent has no private directory or took a later choice, for the host to show
    /// (another user's `/tmp/console-<uid>`, a `$HOME/.cache` that is not private, …): at most
    /// [`MAX_NOTE`] bytes of printable ASCII ([`note_text`]); anything else is malformed.
    /// Untrusted, like everything the agent reports, so it is checked before it is logged or
    /// kept.
    pub directory_note: Option<Vec<u8>>,
}

/// Longest `Hello::directory_note`.
pub const MAX_NOTE: usize = 256;

/// `text` as a directory note may carry it: every byte that is not printable ASCII (space to
/// `~`) becomes `?`, and it is cut to [`MAX_NOTE`] bytes.
#[must_use]
pub fn note_text(text: &str) -> Vec<u8> {
    text.bytes()
        .map(|byte| if (b' '..=b'~').contains(&byte) { byte } else { b'?' })
        .take(MAX_NOTE)
        .collect()
}

/// One file the agent writes into its files directory before it starts the kernel (the
/// integration scripts of `console_kernel::plan`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnFile {
    /// Relative path with `/` separators; no empty, `.`, or `..` component.
    pub path: Vec<u8>,
    /// The contents.
    pub contents: Vec<u8>,
}

/// What the agent starts: the kernel, in a new pseudoterminal, its own session and process
/// group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spawn {
    /// Absolute path of the program, or a name without `/`, looked up on the `PATH` of `env`.
    pub program: Vec<u8>,
    /// Arguments after the program name.
    pub args: Vec<Vec<u8>>,
    /// The **complete** environment of the kernel.
    pub env: Vec<(Vec<u8>, Vec<u8>)>,
    /// Absolute working directory; `None`: the user's home.
    pub cwd: Option<Vec<u8>>,
    /// Columns.
    pub cols: u16,
    /// Rows.
    pub rows: u16,
    /// Files to write first.
    pub files: Vec<SpawnFile>,
    /// The kernel inherits the channel of the `Hello`.
    pub channel: bool,
    /// The user the agent must run as; `None`: any (never root).
    pub user: Option<Vec<u8>>,
    /// The kernel session's CROP token: the agent relays a producer connection only after it
    /// presented this token. `None`: no CROP for this session; the socket is closed.
    pub crop_token: Option<Vec<u8>>,
    /// The `console` command line installed next to the agent (spec §9.2): the agent checks the
    /// installed file and copies the checked bytes to `bin/console` in its files directory,
    /// which the host put on the kernel's `PATH`. `None`: none ships.
    pub cli: Option<Box<CliLink>>,
}

/// The `console` command line the host installed next to the agent ([`Spawn::cli`]): the file's
/// name in the install directory and its SHA-256. The agent copies it into the session only
/// when the installed file is a regular file of the user that nobody else can write, and its
/// bytes have this checksum (ADR-116 amendment).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliLink {
    /// The file name: 1 to [`MAX_TEXT`] bytes of ASCII letters, digits, `.`, `_`, `+`, `-`, not
    /// starting with `.` or `-`.
    pub name: Vec<u8>,
    /// Its SHA-256.
    pub sha256: [u8; 32],
}

/// Checks a file name of the install directory ([`CliLink::name`]).
fn check_file_name(name: &[u8]) -> Result<(), A1Error> {
    let allowed = |byte: &u8| byte.is_ascii_alphanumeric() || b"._+-".contains(byte);
    let plain = !name.is_empty() && name.iter().all(allowed) && !name.starts_with(b".");
    if plain && !name.starts_with(b"-") {
        Ok(())
    } else {
        Err(A1Error::Malformed("a CLI file name"))
    }
}

/// A message from the agent to the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToHost {
    /// The agent is ready for a `Spawn`.
    Hello(Hello),
    /// The agent will not serve, and exits.
    Refused(Refusal),
    /// The kernel runs, with this process ID (in the distribution).
    Spawned {
        /// Process ID.
        pid: u32,
    },
    /// The kernel could not be started; the agent exits.
    SpawnFailed(SpawnFailure),
    /// Terminal output.
    PtyOutput(Vec<u8>),
    /// The terminal's output ended.
    PtyEnd,
    /// Kernel channel bytes from the shell.
    ChannelOutput(Vec<u8>),
    /// The shell closed its end of the channel.
    ChannelEnd,
    /// The kernel process ended (spec §6.6 `Ended`).
    Exited(ExitStatus),
    /// The agent took this many bytes of the stream.
    Credit {
        /// Which stream.
        stream: Stream,
        /// Bytes (1 to the stream's window).
        bytes: u32,
    },
    /// A producer connected and presented the session's token.
    CropOpen {
        /// The connection's number, chosen by the agent.
        conn: u32,
        /// The producer's process ID (in the distribution), when known.
        pid: Option<u32>,
    },
    /// Bytes from a producer.
    CropData {
        /// The connection.
        conn: u32,
        /// The bytes.
        data: Vec<u8>,
    },
    /// The producer closed its connection.
    CropClose {
        /// The connection.
        conn: u32,
    },
    /// The answer to `Translate`.
    Translated {
        /// The request.
        req: u32,
        /// The answer.
        result: Translation,
    },
}

/// A message from the host to the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToAgent {
    /// Start the kernel (once).
    Spawn(Spawn),
    /// Terminal input (keys, replies to the program's queries).
    PtyInput(Vec<u8>),
    /// Kernel channel bytes for the shell.
    ChannelInput(Vec<u8>),
    /// Close the host's side of the kernel channel (spec §4.2 fallback).
    CloseChannel,
    /// The terminal's new size.
    Resize {
        /// Columns.
        cols: u16,
        /// Rows.
        rows: u16,
    },
    /// Signal the kernel.
    Signal(Signal),
    /// The host took this many bytes of the stream.
    Credit {
        /// Which stream.
        stream: Stream,
        /// Bytes (1 to the stream's window).
        bytes: u32,
    },
    /// Bytes for a producer.
    CropData {
        /// The connection.
        conn: u32,
        /// The bytes.
        data: Vec<u8>,
    },
    /// Close a producer's connection, or confirm that it closed; the number is free again.
    CropClose {
        /// The connection.
        conn: u32,
    },
    /// Translate a path inside the distribution (spec §13.4).
    Translate {
        /// The request's number, chosen by the host.
        req: u32,
        /// Which way.
        to: Direction,
        /// The absolute path.
        path: Vec<u8>,
    },
}

/// The build ID of this build of the agent and host: package version and A-1 revision. The
/// checksum of the agent binary, not this, is what makes a copy trusted (spec §6.10).
#[must_use]
pub fn build_id() -> String {
    format!("console-wsl-agent {} A-1.{VERSION}", env!("CARGO_PKG_VERSION"))
}

// --- frame types ---------------------------------------------------------------------------

mod tag {
    pub const HELLO: u8 = 0x01;
    pub const REFUSED: u8 = 0x02;
    pub const SPAWNED: u8 = 0x03;
    pub const SPAWN_FAILED: u8 = 0x04;
    pub const PTY_OUTPUT: u8 = 0x05;
    pub const PTY_END: u8 = 0x06;
    pub const CHANNEL_OUTPUT: u8 = 0x07;
    pub const CHANNEL_END: u8 = 0x08;
    pub const EXITED: u8 = 0x09;
    pub const CREDIT_TO_HOST: u8 = 0x0a;
    pub const CROP_OPEN: u8 = 0x0b;
    pub const CROP_DATA_TO_HOST: u8 = 0x0c;
    pub const CROP_CLOSE_TO_HOST: u8 = 0x0d;
    pub const TRANSLATED: u8 = 0x0e;

    pub const SPAWN: u8 = 0x41;
    pub const PTY_INPUT: u8 = 0x42;
    pub const CHANNEL_INPUT: u8 = 0x43;
    pub const CLOSE_CHANNEL: u8 = 0x44;
    pub const RESIZE: u8 = 0x45;
    pub const SIGNAL: u8 = 0x46;
    pub const CREDIT_TO_AGENT: u8 = 0x47;
    pub const CROP_DATA_TO_AGENT: u8 = 0x48;
    pub const CROP_CLOSE_TO_AGENT: u8 = 0x49;
    pub const TRANSLATE: u8 = 0x4a;
}

// --- encoding ------------------------------------------------------------------------------

/// Builds one frame: the length is filled in by [`Out::finish`].
struct Out {
    buf: Vec<u8>,
}

impl Out {
    fn new(tag: u8) -> Out {
        let mut buf = Vec::with_capacity(64);
        buf.extend_from_slice(&[0, 0, 0, 0, tag]);
        Out { buf }
    }

    fn u8(&mut self, value: u8) {
        self.buf.push(value);
    }

    fn u16(&mut self, value: u16) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    fn u32(&mut self, value: u32) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    fn i32(&mut self, value: i32) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    fn count(&mut self, len: usize, max: usize, what: &'static str) -> Result<(), A1Error> {
        if len > max {
            return Err(A1Error::Limit(what));
        }
        // Bounded by `max`, which is far below `u32::MAX`.
        self.u32(u32::try_from(len).map_err(|_| A1Error::Limit(what))?);
        Ok(())
    }

    fn bytes(&mut self, value: &[u8], max: usize, what: &'static str) -> Result<(), A1Error> {
        self.count(value.len(), max, what)?;
        self.buf.extend_from_slice(value);
        Ok(())
    }

    fn option_bytes(
        &mut self,
        value: Option<&[u8]>,
        max: usize,
        what: &'static str,
    ) -> Result<(), A1Error> {
        match value {
            None => self.u8(0),
            Some(value) => {
                self.u8(1);
                self.bytes(value, max, what)?;
            }
        }
        Ok(())
    }

    fn env(&mut self, env: &[(Vec<u8>, Vec<u8>)]) -> Result<(), A1Error> {
        self.count(env.len(), MAX_ENV, "environment variables")?;
        for (name, value) in env {
            check_env_name(name)?;
            if value.contains(&0) {
                return Err(A1Error::Malformed("a NUL in an environment value"));
            }
            self.bytes(name, MAX_TEXT, "environment variable name")?;
            self.bytes(value, MAX_ENV_VALUE, "environment variable value")?;
        }
        Ok(())
    }

    fn stream(&mut self, stream: Stream) {
        match stream {
            Stream::Pty => self.u8(0),
            Stream::Channel => self.u8(1),
            Stream::Crop(conn) => {
                self.u8(2);
                self.u32(conn);
            }
        }
    }

    fn data(&mut self, data: &[u8]) -> Result<(), A1Error> {
        if data.is_empty() {
            return Err(A1Error::Malformed("an empty data frame"));
        }
        self.bytes(data, MAX_DATA, "data frame")
    }

    fn finish(mut self) -> Result<Vec<u8>, A1Error> {
        let len = self.buf.len() - 4;
        if len > MAX_FRAME {
            return Err(A1Error::TooLarge(len));
        }
        let len = u32::try_from(len).map_err(|_| A1Error::TooLarge(len))?;
        self.buf[..4].copy_from_slice(&len.to_le_bytes());
        Ok(self.buf)
    }
}

fn check_env_name(name: &[u8]) -> Result<(), A1Error> {
    if name.is_empty() || name.contains(&b'=') || name.contains(&0) {
        return Err(A1Error::Malformed("an invalid environment variable name"));
    }
    Ok(())
}

fn check_text(text: &[u8], what: &'static str) -> Result<(), A1Error> {
    if text.contains(&0) {
        return Err(A1Error::Malformed(what));
    }
    Ok(())
}

/// Text the host logs (a directory note, a build ID): printable ASCII only (its length is
/// bounded where it is read).
fn check_printable(text: &[u8], what: &'static str) -> Result<(), A1Error> {
    if !text.iter().all(|byte| (b' '..=b'~').contains(byte)) {
        return Err(A1Error::Malformed(what));
    }
    Ok(())
}

fn check_absolute(path: &[u8], what: &'static str) -> Result<(), A1Error> {
    if path.first() != Some(&b'/') || path.contains(&0) {
        return Err(A1Error::Malformed(what));
    }
    Ok(())
}

/// A path to translate (spec §13.4: absolute paths only, never an option): a Windows path
/// that is drive-absolute (`C:\…`, `C:/…`) or UNC (`\\server\…`) for [`Direction::ToLinux`],
/// a POSIX-absolute one for [`Direction::ToWindows`].
fn check_translate(to: Direction, path: &[u8]) -> Result<(), A1Error> {
    let separator = |byte: &u8| matches!(byte, b'\\' | b'/');
    let absolute = match (to, path) {
        (Direction::ToWindows, [b'/', ..]) => true,
        (Direction::ToLinux, [letter, b':', third, ..]) => {
            letter.is_ascii_alphabetic() && separator(third)
        }
        (Direction::ToLinux, [first, second, ..]) => separator(first) && separator(second),
        _ => false,
    };
    if !absolute || path.contains(&0) {
        return Err(A1Error::Malformed("a path to translate that is not absolute"));
    }
    Ok(())
}

/// A file path of a `Spawn`: relative, `/`-separated, every component a plain name.
fn check_relative(path: &[u8]) -> Result<(), A1Error> {
    let plain =
        |part: &[u8]| !part.is_empty() && part != b"." && part != b".." && !part.contains(&0);
    if path.is_empty() || !path.split(|byte| *byte == b'/').all(plain) {
        return Err(A1Error::Malformed("a file path that is not a plain relative path"));
    }
    Ok(())
}

fn check_size(cols: u16, rows: u16) -> Result<(), A1Error> {
    let valid = |n: u16| (1..=MAX_CELLS).contains(&n);
    if valid(cols) && valid(rows) { Ok(()) } else { Err(A1Error::Malformed("a terminal size")) }
}

/// A credit for data that flows to the host (`data_to_host`) or to the agent: 1 byte to that
/// stream's window.
fn check_credit(stream: Stream, bytes: u32, data_to_host: bool) -> Result<(), A1Error> {
    if bytes == 0 || bytes > stream.window(data_to_host) {
        return Err(A1Error::Malformed("a credit outside its window"));
    }
    Ok(())
}

fn exit_parts(status: ExitStatus) -> (u8, i32) {
    match status {
        ExitStatus::Code(code) => (0, code),
        ExitStatus::Signaled(signal) => (1, signal),
        ExitStatus::Unknown => (2, 0),
    }
}

impl ToHost {
    /// The frame, length prefix included. Fails when a value breaks a bound, so that nothing is
    /// sent that the host would refuse.
    pub fn encode(&self) -> Result<Vec<u8>, A1Error> {
        let mut out;
        match self {
            ToHost::Hello(hello) => {
                out = Out::new(tag::HELLO);
                out.u16(hello.version);
                check_printable(hello.build.as_bytes(), "a build ID that is not printable ASCII")?;
                out.bytes(hello.build.as_bytes(), MAX_BUILD, "build ID")?;
                out.u32(hello.uid);
                for (text, what) in
                    [(&hello.user, "user"), (&hello.home, "home"), (&hello.shell, "shell")]
                {
                    check_text(text, what)?;
                    out.bytes(text, MAX_TEXT, what)?;
                }
                out.env(&hello.env)?;
                match hello.channel {
                    None => out.u8(0),
                    Some(fds) => {
                        out.u8(1);
                        out.u32(fds.from_host);
                        out.u32(fds.to_host);
                    }
                }
                if let Some(dir) = &hello.files_dir {
                    check_absolute(dir, "files directory")?;
                }
                if let Some(socket) = &hello.crop_endpoint {
                    check_absolute(socket, "CROP endpoint")?;
                }
                out.option_bytes(hello.files_dir.as_deref(), MAX_TEXT, "files directory")?;
                out.option_bytes(hello.crop_endpoint.as_deref(), MAX_TEXT, "CROP endpoint")?;
                if let Some(note) = &hello.directory_note {
                    check_printable(note, "a directory note that is not printable ASCII")?;
                }
                out.option_bytes(hello.directory_note.as_deref(), MAX_NOTE, "directory note")?;
            }
            ToHost::Refused(refusal) => {
                out = Out::new(tag::REFUSED);
                out.u8(match refusal {
                    Refusal::Root => 1,
                    Refusal::NoUser => 2,
                });
            }
            ToHost::Spawned { pid } => {
                out = Out::new(tag::SPAWNED);
                out.u32(*pid);
            }
            ToHost::SpawnFailed(failure) => {
                out = Out::new(tag::SPAWN_FAILED);
                out.u8(match failure {
                    SpawnFailure::ProgramNotFound => 1,
                    SpawnFailure::CwdNotFound => 2,
                    SpawnFailure::AccessDenied => 3,
                    SpawnFailure::WrongUser => 4,
                    SpawnFailure::BadRequest => 5,
                    SpawnFailure::Other => 6,
                });
            }
            ToHost::PtyOutput(data) => {
                out = Out::new(tag::PTY_OUTPUT);
                out.data(data)?;
            }
            ToHost::PtyEnd => out = Out::new(tag::PTY_END),
            ToHost::ChannelOutput(data) => {
                out = Out::new(tag::CHANNEL_OUTPUT);
                out.data(data)?;
            }
            ToHost::ChannelEnd => out = Out::new(tag::CHANNEL_END),
            ToHost::Exited(status) => {
                out = Out::new(tag::EXITED);
                let (kind, value) = exit_parts(*status);
                out.u8(kind);
                out.i32(value);
            }
            ToHost::Credit { stream, bytes } => {
                check_credit(*stream, *bytes, false)?;
                out = Out::new(tag::CREDIT_TO_HOST);
                out.stream(*stream);
                out.u32(*bytes);
            }
            ToHost::CropOpen { conn, pid } => {
                out = Out::new(tag::CROP_OPEN);
                out.u32(*conn);
                match pid {
                    None => out.u8(0),
                    Some(pid) => {
                        out.u8(1);
                        out.u32(*pid);
                    }
                }
            }
            ToHost::CropData { conn, data } => {
                out = Out::new(tag::CROP_DATA_TO_HOST);
                out.u32(*conn);
                out.data(data)?;
            }
            ToHost::CropClose { conn } => {
                out = Out::new(tag::CROP_CLOSE_TO_HOST);
                out.u32(*conn);
            }
            ToHost::Translated { req, result } => {
                out = Out::new(tag::TRANSLATED);
                out.u32(*req);
                match result {
                    Translation::Path(path) => {
                        check_text(path, "translated path")?;
                        out.u8(1);
                        out.bytes(path, MAX_TEXT, "translated path")?;
                    }
                    Translation::None => out.u8(2),
                    Translation::Failed => out.u8(3),
                }
            }
        }
        out.finish()
    }

    /// Decodes the frame of `tag` with `payload` (as [`read_frame`] returns them).
    pub fn decode(tag: u8, payload: &[u8]) -> Result<ToHost, A1Error> {
        let mut input = In::new(payload);
        let message = match tag {
            tag::HELLO => {
                let version = input.u16()?;
                let build = input.bytes(MAX_BUILD)?;
                check_printable(build, "a build ID that is not printable ASCII")?;
                let build = String::from_utf8(build.to_vec())
                    .map_err(|_| A1Error::Malformed("a build ID that is not UTF-8"))?;
                let uid = input.u32()?;
                let user = input.text(MAX_TEXT, "user")?;
                let home = input.text(MAX_TEXT, "home")?;
                let shell = input.text(MAX_TEXT, "shell")?;
                let env = input.env()?;
                let channel = match input.u8()? {
                    0 => None,
                    1 => Some(ChannelFds { from_host: input.u32()?, to_host: input.u32()? }),
                    _ => return Err(A1Error::Malformed("an option flag")),
                };
                let files_dir = input.option_bytes(MAX_TEXT)?;
                let crop_endpoint = input.option_bytes(MAX_TEXT)?;
                if let Some(dir) = &files_dir {
                    check_absolute(dir, "files directory")?;
                }
                if let Some(socket) = &crop_endpoint {
                    check_absolute(socket, "CROP endpoint")?;
                }
                let directory_note = input.option_bytes(MAX_NOTE)?;
                if let Some(note) = &directory_note {
                    check_printable(note, "a directory note that is not printable ASCII")?;
                }
                ToHost::Hello(Hello {
                    version,
                    build,
                    uid,
                    user,
                    home,
                    shell,
                    env,
                    channel,
                    files_dir,
                    crop_endpoint,
                    directory_note,
                })
            }
            tag::REFUSED => ToHost::Refused(match input.u8()? {
                1 => Refusal::Root,
                2 => Refusal::NoUser,
                _ => return Err(A1Error::Malformed("a refusal")),
            }),
            tag::SPAWNED => ToHost::Spawned { pid: input.u32()? },
            tag::SPAWN_FAILED => ToHost::SpawnFailed(match input.u8()? {
                1 => SpawnFailure::ProgramNotFound,
                2 => SpawnFailure::CwdNotFound,
                3 => SpawnFailure::AccessDenied,
                4 => SpawnFailure::WrongUser,
                5 => SpawnFailure::BadRequest,
                6 => SpawnFailure::Other,
                _ => return Err(A1Error::Malformed("a spawn failure")),
            }),
            tag::PTY_OUTPUT => ToHost::PtyOutput(input.data()?),
            tag::PTY_END => ToHost::PtyEnd,
            tag::CHANNEL_OUTPUT => ToHost::ChannelOutput(input.data()?),
            tag::CHANNEL_END => ToHost::ChannelEnd,
            tag::EXITED => {
                let kind = input.u8()?;
                let value = input.i32()?;
                ToHost::Exited(match kind {
                    0 => ExitStatus::Code(value),
                    1 => ExitStatus::Signaled(value),
                    2 if value == 0 => ExitStatus::Unknown,
                    _ => return Err(A1Error::Malformed("an exit status")),
                })
            }
            tag::CREDIT_TO_HOST => {
                let stream = input.stream()?;
                let bytes = input.u32()?;
                check_credit(stream, bytes, false)?;
                ToHost::Credit { stream, bytes }
            }
            tag::CROP_OPEN => {
                let conn = input.u32()?;
                let pid = match input.u8()? {
                    0 => None,
                    1 => Some(input.u32()?),
                    _ => return Err(A1Error::Malformed("an option flag")),
                };
                ToHost::CropOpen { conn, pid }
            }
            tag::CROP_DATA_TO_HOST => {
                let conn = input.u32()?;
                ToHost::CropData { conn, data: input.data()? }
            }
            tag::CROP_CLOSE_TO_HOST => ToHost::CropClose { conn: input.u32()? },
            tag::TRANSLATED => {
                let req = input.u32()?;
                let result = match input.u8()? {
                    1 => Translation::Path(input.text(MAX_TEXT, "translated path")?),
                    2 => Translation::None,
                    3 => Translation::Failed,
                    _ => return Err(A1Error::Malformed("a translation")),
                };
                ToHost::Translated { req, result }
            }
            other => return Err(A1Error::UnknownType(other)),
        };
        input.end()?;
        Ok(message)
    }

    /// Writes the frame to `out` (not flushed).
    pub fn write_to(&self, out: &mut impl Write) -> Result<(), A1Error> {
        out.write_all(&self.encode()?)?;
        Ok(())
    }

    /// Reads the next frame from `input`: `Ok(None)` at the end of the stream between frames.
    pub fn read_from(input: &mut impl Read) -> Result<Option<ToHost>, A1Error> {
        match read_frame(input)? {
            Some((tag, payload)) => ToHost::decode(tag, &payload).map(Some),
            None => Ok(None),
        }
    }
}

impl ToAgent {
    /// The frame, length prefix included. Fails when a value breaks a bound.
    pub fn encode(&self) -> Result<Vec<u8>, A1Error> {
        let mut out;
        match self {
            ToAgent::Spawn(spawn) => {
                if spawn.program.is_empty() {
                    return Err(A1Error::Malformed("an empty program"));
                }
                check_text(&spawn.program, "program")?;
                check_size(spawn.cols, spawn.rows)?;
                out = Out::new(tag::SPAWN);
                out.bytes(&spawn.program, MAX_TEXT, "program")?;
                out.count(spawn.args.len(), MAX_ARGS, "arguments")?;
                for arg in &spawn.args {
                    check_text(arg, "argument")?;
                    out.bytes(arg, MAX_TEXT, "argument")?;
                }
                out.env(&spawn.env)?;
                if let Some(cwd) = &spawn.cwd {
                    check_absolute(cwd, "working directory")?;
                }
                out.option_bytes(spawn.cwd.as_deref(), MAX_TEXT, "working directory")?;
                out.u16(spawn.cols);
                out.u16(spawn.rows);
                out.count(spawn.files.len(), MAX_FILES, "files")?;
                for file in &spawn.files {
                    check_relative(&file.path)?;
                    out.bytes(&file.path, MAX_TEXT, "file path")?;
                    out.bytes(&file.contents, MAX_FILE, "file")?;
                }
                out.u8(u8::from(spawn.channel));
                if let Some(user) = &spawn.user {
                    check_text(user, "user")?;
                }
                out.option_bytes(spawn.user.as_deref(), MAX_TEXT, "user")?;
                if let Some(token) = &spawn.crop_token
                    && !TOKEN_LEN.contains(&token.len())
                {
                    return Err(A1Error::Limit("CROP token"));
                }
                out.option_bytes(spawn.crop_token.as_deref(), *TOKEN_LEN.end(), "CROP token")?;
                if let Some(cli) = &spawn.cli {
                    check_file_name(&cli.name)?;
                }
                let name = spawn.cli.as_ref().map(|cli| cli.name.as_slice());
                out.option_bytes(name, MAX_TEXT, "CLI file name")?;
                if let Some(cli) = &spawn.cli {
                    out.bytes(&cli.sha256, cli.sha256.len(), "CLI checksum")?;
                }
            }
            ToAgent::PtyInput(data) => {
                out = Out::new(tag::PTY_INPUT);
                out.data(data)?;
            }
            ToAgent::ChannelInput(data) => {
                out = Out::new(tag::CHANNEL_INPUT);
                out.data(data)?;
            }
            ToAgent::CloseChannel => out = Out::new(tag::CLOSE_CHANNEL),
            ToAgent::Resize { cols, rows } => {
                check_size(*cols, *rows)?;
                out = Out::new(tag::RESIZE);
                out.u16(*cols);
                out.u16(*rows);
            }
            ToAgent::Signal(signal) => {
                out = Out::new(tag::SIGNAL);
                out.u8(match signal {
                    Signal::Interrupt => 1,
                    Signal::Terminate => 2,
                    Signal::Kill => 3,
                });
            }
            ToAgent::Credit { stream, bytes } => {
                check_credit(*stream, *bytes, true)?;
                out = Out::new(tag::CREDIT_TO_AGENT);
                out.stream(*stream);
                out.u32(*bytes);
            }
            ToAgent::CropData { conn, data } => {
                out = Out::new(tag::CROP_DATA_TO_AGENT);
                out.u32(*conn);
                out.data(data)?;
            }
            ToAgent::CropClose { conn } => {
                out = Out::new(tag::CROP_CLOSE_TO_AGENT);
                out.u32(*conn);
            }
            ToAgent::Translate { req, to, path } => {
                check_translate(*to, path)?;
                out = Out::new(tag::TRANSLATE);
                out.u32(*req);
                out.u8(match to {
                    Direction::ToLinux => 1,
                    Direction::ToWindows => 2,
                });
                out.bytes(path, MAX_TEXT, "path to translate")?;
            }
        }
        out.finish()
    }

    /// Decodes the frame of `tag` with `payload` (as [`read_frame`] returns them).
    pub fn decode(tag: u8, payload: &[u8]) -> Result<ToAgent, A1Error> {
        let mut input = In::new(payload);
        let message = match tag {
            tag::SPAWN => {
                let program = input.text(MAX_TEXT, "program")?;
                if program.is_empty() {
                    return Err(A1Error::Malformed("an empty program"));
                }
                let count = input.count(MAX_ARGS)?;
                let mut args = Vec::with_capacity(count.min(64));
                for _ in 0..count {
                    args.push(input.text(MAX_TEXT, "argument")?);
                }
                let env = input.env()?;
                let cwd = input.option_bytes(MAX_TEXT)?;
                if let Some(cwd) = &cwd {
                    check_absolute(cwd, "working directory")?;
                }
                let cols = input.u16()?;
                let rows = input.u16()?;
                check_size(cols, rows)?;
                let count = input.count(MAX_FILES)?;
                let mut files = Vec::with_capacity(count);
                for _ in 0..count {
                    let path = input.bytes(MAX_TEXT)?.to_vec();
                    check_relative(&path)?;
                    let contents = input.bytes(MAX_FILE)?.to_vec();
                    files.push(SpawnFile { path, contents });
                }
                let channel = match input.u8()? {
                    0 => false,
                    1 => true,
                    _ => return Err(A1Error::Malformed("a flag")),
                };
                let user = input.option_bytes(MAX_TEXT)?;
                if let Some(user) = &user {
                    check_text(user, "user")?;
                }
                let crop_token = input.option_bytes(*TOKEN_LEN.end())?;
                if crop_token.as_ref().is_some_and(|token| !TOKEN_LEN.contains(&token.len())) {
                    return Err(A1Error::Malformed("a CROP token"));
                }
                let cli = match input.option_bytes(MAX_TEXT)? {
                    Some(name) => {
                        check_file_name(&name)?;
                        let sha256: [u8; 32] = input
                            .bytes(32)?
                            .try_into()
                            .map_err(|_| A1Error::Malformed("a CLI checksum"))?;
                        Some(Box::new(CliLink { name, sha256 }))
                    }
                    None => None,
                };
                ToAgent::Spawn(Spawn {
                    program,
                    args,
                    env,
                    cwd,
                    cols,
                    rows,
                    files,
                    channel,
                    user,
                    crop_token,
                    cli,
                })
            }
            tag::PTY_INPUT => ToAgent::PtyInput(input.data()?),
            tag::CHANNEL_INPUT => ToAgent::ChannelInput(input.data()?),
            tag::CLOSE_CHANNEL => ToAgent::CloseChannel,
            tag::RESIZE => {
                let cols = input.u16()?;
                let rows = input.u16()?;
                check_size(cols, rows)?;
                ToAgent::Resize { cols, rows }
            }
            tag::SIGNAL => ToAgent::Signal(match input.u8()? {
                1 => Signal::Interrupt,
                2 => Signal::Terminate,
                3 => Signal::Kill,
                _ => return Err(A1Error::Malformed("a signal")),
            }),
            tag::CREDIT_TO_AGENT => {
                let stream = input.stream()?;
                let bytes = input.u32()?;
                check_credit(stream, bytes, true)?;
                ToAgent::Credit { stream, bytes }
            }
            tag::CROP_DATA_TO_AGENT => {
                let conn = input.u32()?;
                ToAgent::CropData { conn, data: input.data()? }
            }
            tag::CROP_CLOSE_TO_AGENT => ToAgent::CropClose { conn: input.u32()? },
            tag::TRANSLATE => {
                let req = input.u32()?;
                let to = match input.u8()? {
                    1 => Direction::ToLinux,
                    2 => Direction::ToWindows,
                    _ => return Err(A1Error::Malformed("a direction")),
                };
                let path = input.bytes(MAX_TEXT)?.to_vec();
                check_translate(to, &path)?;
                ToAgent::Translate { req, to, path }
            }
            other => return Err(A1Error::UnknownType(other)),
        };
        input.end()?;
        Ok(message)
    }

    /// Writes the frame to `out` (not flushed).
    pub fn write_to(&self, out: &mut impl Write) -> Result<(), A1Error> {
        out.write_all(&self.encode()?)?;
        Ok(())
    }

    /// Reads the next frame from `input`: `Ok(None)` at the end of the stream between frames.
    pub fn read_from(input: &mut impl Read) -> Result<Option<ToAgent>, A1Error> {
        match read_frame(input)? {
            Some((tag, payload)) => ToAgent::decode(tag, &payload).map(Some),
            None => Ok(None),
        }
    }
}

// --- decoding ------------------------------------------------------------------------------

/// A payload being decoded: every read is bounded by what is left.
struct In<'a> {
    rest: &'a [u8],
}

impl<'a> In<'a> {
    fn new(payload: &'a [u8]) -> In<'a> {
        In { rest: payload }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], A1Error> {
        if len > self.rest.len() {
            return Err(A1Error::Malformed("a field is cut short"));
        }
        let (head, rest) = self.rest.split_at(len);
        self.rest = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], A1Error> {
        let mut array = [0u8; N];
        array.copy_from_slice(self.take(N)?);
        Ok(array)
    }

    fn u8(&mut self) -> Result<u8, A1Error> {
        Ok(self.array::<1>()?[0])
    }

    fn u16(&mut self) -> Result<u16, A1Error> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    fn u32(&mut self) -> Result<u32, A1Error> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn i32(&mut self) -> Result<i32, A1Error> {
        Ok(i32::from_le_bytes(self.array()?))
    }

    fn count(&mut self, max: usize) -> Result<usize, A1Error> {
        let count = usize::try_from(self.u32()?).map_err(|_| A1Error::Limit("a count"))?;
        if count > max {
            return Err(A1Error::Limit("a count"));
        }
        Ok(count)
    }

    fn bytes(&mut self, max: usize) -> Result<&'a [u8], A1Error> {
        let len = self.count(max)?;
        self.take(len)
    }

    fn text(&mut self, max: usize, what: &'static str) -> Result<Vec<u8>, A1Error> {
        let text = self.bytes(max)?;
        check_text(text, what)?;
        Ok(text.to_vec())
    }

    fn option_bytes(&mut self, max: usize) -> Result<Option<Vec<u8>>, A1Error> {
        match self.u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.bytes(max)?.to_vec())),
            _ => Err(A1Error::Malformed("an option flag")),
        }
    }

    fn env(&mut self) -> Result<EnvVars, A1Error> {
        let count = self.count(MAX_ENV)?;
        let mut env = Vec::with_capacity(count.min(256));
        for _ in 0..count {
            let name = self.bytes(MAX_TEXT)?.to_vec();
            check_env_name(&name)?;
            let value = self.text(MAX_ENV_VALUE, "an environment value")?;
            env.push((name, value));
        }
        Ok(env)
    }

    fn stream(&mut self) -> Result<Stream, A1Error> {
        match self.u8()? {
            0 => Ok(Stream::Pty),
            1 => Ok(Stream::Channel),
            2 => Ok(Stream::Crop(self.u32()?)),
            _ => Err(A1Error::Malformed("a stream")),
        }
    }

    fn data(&mut self) -> Result<Vec<u8>, A1Error> {
        let data = self.bytes(MAX_DATA)?;
        if data.is_empty() {
            return Err(A1Error::Malformed("an empty data frame"));
        }
        Ok(data.to_vec())
    }

    fn end(&self) -> Result<(), A1Error> {
        if self.rest.is_empty() { Ok(()) } else { Err(A1Error::Malformed("bytes left over")) }
    }
}

/// Fills `buf` from `input`: `Ok(false)` when the stream ended before the first byte, an error
/// when it ended after it.
fn fill(input: &mut impl Read, buf: &mut [u8]) -> Result<bool, A1Error> {
    let mut filled = 0;
    while filled < buf.len() {
        match input.read(&mut buf[filled..]) {
            Ok(0) if filled == 0 => return Ok(false),
            Ok(0) => return Err(A1Error::Truncated),
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(A1Error::Io(error)),
        }
    }
    Ok(true)
}

/// Reads one frame: its type and payload. `Ok(None)` when the stream ended between frames.
/// The payload is read only after its length was checked against [`MAX_FRAME`].
pub fn read_frame(input: &mut impl Read) -> Result<Option<(u8, Vec<u8>)>, A1Error> {
    let mut len = [0u8; 4];
    if !fill(input, &mut len)? {
        return Ok(None);
    }
    let len =
        usize::try_from(u32::from_le_bytes(len)).map_err(|_| A1Error::TooLarge(usize::MAX))?;
    if len == 0 {
        return Err(A1Error::Malformed("a frame without a type"));
    }
    if len > MAX_FRAME {
        return Err(A1Error::TooLarge(len));
    }
    let mut frame = vec![0u8; len];
    if !fill(input, &mut frame)? {
        return Err(A1Error::Truncated);
    }
    let payload = frame.split_off(1);
    Ok(Some((frame[0], payload)))
}

/// Reads and checks the peer's preamble.
pub fn read_preamble(input: &mut impl Read, expected: &[u8; 8]) -> Result<(), A1Error> {
    let mut preamble = [0u8; 8];
    if !fill(input, &mut preamble)? {
        return Err(A1Error::Truncated);
    }
    if &preamble == expected { Ok(()) } else { Err(A1Error::BadPreamble) }
}

// --- flow control --------------------------------------------------------------------------

/// The sending side of a credited stream: how much may still be sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreditWindow {
    available: u32,
    window: u32,
}

impl CreditWindow {
    /// A full window of `window` bytes.
    #[must_use]
    pub const fn new(window: u32) -> CreditWindow {
        CreditWindow { available: window, window }
    }

    /// Bytes that may be sent now.
    #[must_use]
    pub const fn available(&self) -> u32 {
        self.available
    }

    /// Takes up to `wanted` bytes of the window and returns how many may be sent (0 when it is
    /// used up).
    pub fn take(&mut self, wanted: usize) -> usize {
        let take = u32::try_from(wanted).unwrap_or(u32::MAX).min(self.available);
        self.available -= take;
        take as usize
    }

    /// The receiver returned `bytes`. More than was taken is a protocol violation.
    pub fn grant(&mut self, bytes: u32) -> Result<(), A1Error> {
        match self.available.checked_add(bytes) {
            Some(available) if available <= self.window => {
                self.available = available;
                Ok(())
            }
            _ => Err(A1Error::Violation("credit beyond the window")),
        }
    }
}

/// The receiving side of a credited stream: what arrived and was not yet taken, and the credit
/// still to be returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Inflow {
    /// Bytes received and not yet returned as credit.
    outstanding: u32,
    /// Bytes taken by the consumer and not yet returned.
    unreported: u32,
    window: u32,
}

impl Inflow {
    /// A stream with a window of `window` bytes.
    #[must_use]
    pub const fn new(window: u32) -> Inflow {
        Inflow { outstanding: 0, unreported: 0, window }
    }

    /// `len` bytes arrived. Beyond the window it is a protocol violation: the sender did not
    /// wait for credit.
    pub fn received(&mut self, len: usize) -> Result<(), A1Error> {
        let len = u32::try_from(len).map_err(|_| A1Error::Violation("data beyond the window"))?;
        match self.outstanding.checked_add(len) {
            Some(outstanding) if outstanding <= self.window => {
                self.outstanding = outstanding;
                Ok(())
            }
            _ => Err(A1Error::Violation("data beyond the window")),
        }
    }

    /// The consumer took `len` bytes. Returns the credit to send now, if any: credit goes back
    /// in batches of at least a quarter of the window, or all of it once everything received
    /// has been taken, so that a reader of small pieces does not send a frame per piece.
    pub fn consumed(&mut self, len: usize) -> Option<u32> {
        let len = u32::try_from(len).unwrap_or(u32::MAX).min(self.outstanding - self.unreported);
        self.unreported += len;
        let drained = self.unreported == self.outstanding;
        if self.unreported > 0 && (self.unreported >= self.window / 4 || drained) {
            let credit = self.unreported;
            self.outstanding -= credit;
            self.unreported = 0;
            Some(credit)
        } else {
            None
        }
    }

    /// Bytes received and not yet taken.
    #[must_use]
    pub const fn buffered(&self) -> u32 {
        self.outstanding - self.unreported
    }
}

#[cfg(test)]
#[path = "protocol_tests.rs"]
mod tests;

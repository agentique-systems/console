//! The session engine, sans I/O (spec §4.2–§4.5, §5.2, §5.3, §6.3, §6.5, §6.8, §10.3).
//!
//! One [`Engine`] is the live machinery of one kernel session inside its session host. It owns
//! the marker scanner, the emulator, the host's side of the kernel channel, and the host's half
//! of host protocol 1.0, and nothing that does I/O: its driver (`apps/console-host`) feeds it
//! pseudoterminal bytes, kernel-channel lines, daemon messages, and the outcome of what it
//! asked for, and carries out the [`Action`]s it returns and writes the frames it yields
//! ([`Engine::poll_message`]).
//!
//! **Two clocks.** Events carry wall-clock [`Timestamp`]s (the driver passes them with what it
//! feeds). Timers run on the driver's monotonic clock ([`Engine::tick`],
//! [`Engine::next_deadline`]), so that a change of the wall clock neither holds a screen update
//! nor ends a synchronized update, a burst of background output, or the wait for a kernel early
//! (spec §5.3).
//!
//! ```text
//! PTY bytes ──pty_output──▶ marker scanner ──▶ pieces, in order
//!     pieces ──▶ emulator ──▶ output lines of the current stream ──▶ reliable `output`
//!        │          ├─▶ replies ──▶ Action::Write
//!        │          └─▶ screen changes ──tick──▶ `screen` (the live run, only while watched)
//!        └─▶ markers at their byte position: run boundaries (OSC 7711), title and directory
//!            (OSC 0/2/7/9;9), clipboard writes (OSC 52) ──▶ `clipboard_write` as the daemon's
//!            verdict lets them (host 1.2), kitty graphics (APC) rejected or discarded (spec
//!            §9.4, §12.2)
//! channel lines ──channel_line──▶ hello, ready, finished ──▶ run events
//! daemon `submit_run` ──▶ Action::Channel(`run …`); `input` ──▶ Action::Write
//! ```
//!
//! **Levels (spec §4.2).** A Raw-level kernel is one run for its whole life, handed over at
//! `launch`; its end is the kernel's exit. A Full-level kernel gets runs over its kernel channel
//! (`engine_full.rs`): the host starts it with the channel, finds the end of its start-up output
//! at the hello marker, and from then on attributes every byte by the in-band markers of runs
//! that carry their single-use tokens. A Prompt-level kernel (`engine_prompt.rs`: cmd.exe, Git
//! Bash) gets each run typed into the terminal at its prompt, and its boundaries come from the
//! prompt markers its prompt writes, which carry no token (unverified, spec §4.9). If the
//! integration does not start, the session falls back by itself: a Full-level kernel whose
//! shell marks its prompt without it (PowerShell) to Prompt level, any other to Raw level,
//! where the kernel becomes the fallback run the launch named (host 1.1; host.md "Fallback to
//! Raw level").
//!
//! **Attribution (spec §4.5).** Every line the emulator produces belongs to exactly one stream:
//! the start-up output until the hello marker; a run between its start (or output) marker and
//! its end marker; background output between runs, in numbered bursts that end after
//! [`BACKGROUND_GAP`] of silence. At each boundary the rows still on the screen are the last
//! lines of the stream that ends, and the next stream starts on a cleared screen with the
//! terminal's modes kept (spec §5.3, `console_terminal::Emulator::finish_run`).
//!
//! Invariants (tested in `engine_tests.rs` and `engine_full_tests.rs`):
//!
//! * **Order, no loss, no duplicate.** Every line the emulator produces is put into exactly one
//!   reliable `output` message with consecutive line indexes within its stream, and every
//!   reliable message keeps its sequence number for the host's lifetime. After a reconnect the
//!   engine sends nothing reliable before the daemon's `ack`, then resends everything after it,
//!   in order (`docs/protocols/host.md` "Reliability").
//! * **Credit.** `output` and `screen` are sent only within the daemon's window; `input` is
//!   accepted only within the window the engine opened, and its credit returns when its bytes
//!   are written or when it is dropped. A new connection's input window opens only once no
//!   input of an earlier connection waits to be written.
//! * **Budget.** The engine takes pseudoterminal bytes only while nothing reliable waits to be
//!   sent and unacknowledged messages leave room for one emulator feed
//!   ([`console_terminal::MAX_PENDING_BYTES`]) within [`HOST_UNACKED_BUDGET`] (spec §10.3: 8
//!   MB). The bytes of one [`Engine::pty_output`] call (the session host passes at most 64 KiB
//!   at a time) wait, scanned, until the emulator has taken them; one feed adds at most that
//!   bound plus the output of one library piece
//!   (`console_terminal::VtScreen::feed`), so held output stays at 8 MB except for that piece.
//!   Otherwise the driver stops reading and the program blocks in the OS (spec §6.5). The
//!   budget counts encoded bytes, and unacknowledged messages are held as the encoded frames
//!   that are sent (and resent), so the memory they take is what the budget counts.
//! * **Screens only while watched.** After a (re)connection no `screen` is sent until
//!   `watch_screen`; the first one after it is a reset carrying the whole screen. Screens are
//!   of the live run only: a Raw run, a Full run between its start and end markers, or a
//!   Prompt run from its typing to the next prompt.
//! * **Clipboard writes only as the daemon decides** (host 1.2, `docs/protocols/host.md`
//!   "Clipboard (1.2)"). An OSC 52 read is never answered. A write is reported only where the
//!   verdict the daemon sent on the current connection lets it through
//!   ([`host::ClipboardGate`]): the host keeps no verdict across connections and holds at most
//!   one write until it hears one. Writes let through go out in order within the daemon's
//!   credit; of those the credit does not cover yet only one waits, the newest. The newest not
//!   sent when the connection ends waits for the next connection's verdict like any other.
//!   Nothing goes to a daemon below 1.2.

use std::collections::VecDeque;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use console_domain::clipboard::{ClipboardVerdict, ClipboardWrite};
use console_domain::env::{EnvPath, ExecEnv};
use console_domain::ids::{KernelSessionId, RunId};
use console_domain::kernel::{
    FailureReason, KernelExit, KernelLevel, LaunchSpec, LostReason, TerminalSize, WslKernel,
};
use console_domain::output::LogicalLine;
use console_domain::time::Timestamp;
use console_kernel::{Marker, PromptMarkers};
use console_protocol::Channel;
use console_protocol::common::error::RemoteError;
use console_protocol::common::handshake::{self, ClientKind, HandshakeError};
use console_protocol::common::{ConvertError, STREAM_TARGET_LEN, WireId, codec, pb as common_pb};
use console_protocol::frame::HEADER_LEN;
use console_protocol::host::{
    self, Consumption, CreditError, HOST_UNACKED_BUDGET, HandedRun, HostCommand, HostEvent,
    HostStatus, InputSequence, OutputStream, ScreenWatch, Submission, Window, pb,
};
use console_terminal::{
    self as vt, CONSOLE_OSC, Chunk, Emulator, MAX_PENDING_BYTES, MarkerScanner, OutputEvent,
    VtScreen,
};
use prost::Message;

use crate::convert;
use crate::input::InputEncoder;
use crate::osc::{self, Report};

use pb::daemon_message::Body as DaemonBody;
use pb::host_message::Body as HostBody;

#[path = "engine_full.rs"]
mod full;

#[path = "engine_prompt.rs"]
mod prompt;

#[path = "engine_crop.rs"]
mod crop;

pub use crop::{CropGate, CropTaken};

pub use full::KernelChannel;

/// How the driver set up the kernel's integration (see [`Engine::spawned`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Integration {
    /// Full level: the kernel channel.
    Full(KernelChannel),
    /// Prompt level: the shell marks its prompt (`console_kernel::marker`).
    Prompt(PromptMarkers),
}

/// Shortest time between two live-screen updates, in milliseconds *(tunable)*: under heavy
/// output the screen is sent at most this often (coalesced, spec §5.2, §6.5); a single change
/// after a quiet moment goes out at once.
pub const SCREEN_INTERVAL_MS: u64 = 4;

/// How long a synchronized update (DEC 2026) may hold the screen, in milliseconds (spec §5.3:
/// 150 ms *(tunable)*).
pub const SYNC_TIMEOUT_MS: u64 = 150;

/// Silence after which background output starts a new burst (spec §4.5 rule 2: 2 s
/// *(tunable)*). It counts only while the engine takes output, so output that waits for a
/// daemon is never split.
pub const BACKGROUND_GAP: Duration = Duration::from_secs(2);

/// A message for the daemon as a frame of the host protocol, ready to be written as it is: a
/// 4-byte length and the protobuf payload (`console_protocol::common::codec`).
pub type Frame = Bytes;

/// `message` as a [`Frame`], with its payload length: what credit and the budget count
/// (`docs/protocols/host.md` "Flow control": the encoded length, frame header excluded).
fn frame(message: &pb::HostMessage) -> (Frame, u64) {
    let mut buf = BytesMut::new();
    // Every message the engine builds fits one frame (1 MiB): an `output` message closes before
    // the line that would take it past `STREAM_TARGET_LEN` (64 KiB), so it holds at most that
    // or a single line; a line segment carries at most `MAX_TEXT_BYTES` (16 KiB) of text, no
    // links, and at most one style run (under 40 bytes) per byte of text, so under 700 KiB;
    // screen parts are cut at about `STREAM_TARGET_LEN` from rows of at most one segment each;
    // everything else is a few bytes. A growing buffer takes any length, so encoding cannot
    // fail.
    codec().encode(message, &mut buf).expect("a host message fits one frame");
    let len = (buf.len() - HEADER_LEN) as u64;
    (buf.freeze(), len)
}

/// Where the kernel is in its life, as the engine sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelPhase {
    /// No `launch` yet.
    NotLaunched,
    /// [`Action::Spawn`] was issued; waiting for [`Engine::spawned`] or
    /// [`Engine::spawn_failed`].
    Spawning,
    /// The kernel runs.
    Running,
    /// The kernel ended, could not start, or was never launched and the daemon ended the
    /// session. Final.
    Ended,
}

/// The credit of an input event that waits to be written: hand it back to
/// [`Engine::written`] once the bytes of its [`Action::Write`] are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteCredit {
    epoch: u64,
    bytes: u64,
}

/// What the driver has to do for the engine, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Start the kernel in a pseudoterminal of `size`, contained (spec §6.3), then report
    /// [`Engine::spawned`] or [`Engine::spawn_failed`]. A Full- or Prompt-level launch is
    /// started with its integration (a Full-level one with a kernel channel) when the driver
    /// has a plan for it (spec §4.2, §4.3, `console_kernel::plan`).
    Spawn {
        /// What to start.
        launch: LaunchSpec,
        /// The terminal size.
        size: TerminalSize,
    },
    /// Write `bytes` to the pseudoterminal (input, or replies to the program's queries), then,
    /// if `credit` is set, report it to [`Engine::written`].
    Write {
        /// The bytes.
        bytes: Vec<u8>,
        /// The credit to return once written.
        credit: Option<WriteCredit>,
    },
    /// Write a run's text, as the host types it into a Prompt-level shell (spec §4.2), to the
    /// pseudoterminal, in order with [`Action::Write`]. Never dropped: unlike replies, it is
    /// bounded by the size of a run's text.
    Type(Vec<u8>),
    /// Resize the pseudoterminal.
    Resize(TerminalSize),
    /// Interrupt the foreground program (spec §6.7).
    Interrupt,
    /// End the kernel gracefully (spec §6.7).
    Terminate,
    /// End the kernel forcibly (spec §6.7).
    Kill,
    /// Write one line (LF included) to the kernel channel (spec §4.3, K-0). Lines are written
    /// in order; a line for a channel that is gone is dropped.
    Channel(Vec<u8>),
    /// K-0 `rebind` (Windows): create a second channel, hand the shell's ends of it to process
    /// `pid` of the session's containment, not inheritable (`console_pty::Pty::hand_over`),
    /// read it, and report the names with [`Engine::rebind_ready`] or the failure with
    /// [`Engine::rebind_failed`]. Later [`Action::Channel`] lines still go to the first channel
    /// until [`Action::SwitchChannel`].
    Rebind {
        /// The kernel's process (from its `hello`).
        pid: u32,
    },
    /// The kernel uses the channel of the last [`Action::Rebind`]: write further lines there
    /// and close the host's ends of the first one.
    SwitchChannel,
    /// Close the host's ends of the kernel channel: the integration did not start in time and
    /// the session continues at Raw level (spec §4.2). A kernel that starts later finds the
    /// channel closed.
    CloseChannel,
    /// The daemon's `translate_path` (host 1.3) for a WSL2 kernel that runs through its agent:
    /// translate the path inside the distribution (spec §13.4, `wslpath` rules), off the loop
    /// (it may take up to 2 s), and report the answer once with [`Engine::path_answered`] and
    /// this `epoch`. Every other session answers UNAVAILABLE by itself.
    Translate {
        /// The daemon connection that asked.
        epoch: u64,
        /// The question.
        query: host::PathQuery,
    },
    /// The daemon's `resolve_link` (host 1.3) for such a kernel: the file the `file:` URI names
    /// in the distribution and its Windows form, reported once with [`Engine::link_answered`].
    Resolve {
        /// The daemon connection that asked.
        epoch: u64,
        /// The question.
        query: host::LinkQuery,
    },
}

/// The daemon broke host protocol 1.0, or refused this host. The driver closes the connection;
/// the engine keeps its state for the next one.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProtocolError {
    /// The daemon answered with an error.
    #[error("the daemon sent an error: {0}")]
    Remote(RemoteError),
    /// The handshake failed.
    #[error(transparent)]
    Handshake(#[from] HandshakeError),
    /// The daemon serves another release channel than the host's (spec §6.8: each channel has
    /// its own daemon, and a host serves the daemon of the channel that started it).
    #[error("the daemon serves channel {got}, not {expected}")]
    WrongChannel {
        /// The host's channel.
        expected: Channel,
        /// The channel the daemon named in its `hello_ack`.
        got: Channel,
    },
    /// A message did not convert.
    #[error(transparent)]
    Convert(#[from] ConvertError),
    /// The credit window was violated.
    #[error(transparent)]
    Credit(#[from] CreditError),
    /// An acknowledgement of messages that were never sent, or of less than was acknowledged
    /// before (those messages are gone).
    #[error("acknowledgement through {through_seq}: acknowledged {acked}, sent before {sent}")]
    BadAck {
        /// The acknowledgement.
        through_seq: u64,
        /// What was acknowledged before.
        acked: u64,
        /// The first sequence number not sent yet.
        sent: u64,
    },
    /// A message that is not valid at this point.
    #[error("unexpected: {0}")]
    Unexpected(&'static str),
}

/// One reliable message, kept until the daemon acknowledges it.
#[derive(Debug, Clone)]
struct Reliable {
    seq: u64,
    /// The message as it is sent and resent, encoded (spec §10.3: the budget counts encoded
    /// bytes; a decoded message takes several times as much memory).
    frame: Frame,
    /// Its payload length.
    len: u64,
    /// It counts against the daemon's credit (`output`).
    data: bool,
}

/// The phase of the current daemon connection. A connection becomes current only once its
/// `hello_ack` has been accepted ([`Engine::hello_answered`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// `status` sent; waiting for the daemon's first `ack`.
    Ack,
    /// Resumed: everything flows.
    Ready,
}

/// The state that belongs to one daemon connection and dies with it.
#[derive(Debug)]
struct Conn {
    epoch: u64,
    phase: Phase,
    /// The connection carries OSC 52 writes (host 1.2, [`host::supports_clipboard`]).
    clipboard: bool,
    /// The daemon's window for `output`, `screen`, and `clipboard_write`.
    credit: host::Credit,
    /// The window opened for the daemon's `input`; `None` until opened.
    input: Option<Window>,
    watch: ScreenWatch,
    /// The next screen update must be a reset with the whole screen.
    needs_full: bool,
    /// Messages that need no credit and no order with reliable ones.
    control: VecDeque<Frame>,
    /// Input credit consumed and not yet returned.
    credit_to_return: u64,
    /// Parts of a screen update not yet sent, with their payload lengths.
    screen_parts: VecDeque<(Frame, u64)>,
    /// The connection carries path and link questions (host 1.3, [`host::supports_paths`]).
    paths: bool,
}

fn host_message(body: HostBody) -> pb::HostMessage {
    pb::HostMessage { seq: 0, body: Some(body) }
}

/// A message without a sequence number, as a frame.
fn unsequenced(body: HostBody) -> Frame {
    frame(&host_message(body)).0
}

/// A directory `text` a kernel in `env` reported, as a path of that execution environment
/// (spec §13.4): a path of the host for a kernel on the host, a path of its distribution for a
/// WSL2 kernel. `None` when it is not a valid absolute path there, so it becomes unknown
/// (host.md "Program-controlled text").
pub(crate) fn kernel_path(env: &ExecEnv, text: &str) -> Option<EnvPath> {
    let path = match env {
        ExecEnv::Host => EnvPath::Host(std::path::PathBuf::from(text)),
        ExecEnv::Wsl { distro } if text.starts_with('/') => {
            EnvPath::Wsl { distro: distro.clone(), path: text.to_owned() }
        }
        ExecEnv::Wsl { .. } => return None,
    };
    path.validate().ok().map(|()| path)
}

impl Conn {
    fn new(epoch: u64, clipboard: bool) -> Self {
        Self {
            epoch,
            phase: Phase::Ack,
            clipboard,
            credit: host::Credit::new(),
            input: None,
            watch: ScreenWatch::new(),
            needs_full: false,
            control: VecDeque::new(),
            credit_to_return: 0,
            screen_parts: VecDeque::new(),
            paths: false,
        }
    }

    /// Opens the input window (spec §6.3: "the host opens its window right after status").
    fn open_input_window(&mut self) {
        // `HOST_INPUT_WINDOW` is at least `MIN_WINDOW`, so opening cannot fail.
        if let Ok((window, grant)) = Window::open(host::HOST_INPUT_WINDOW) {
            self.input = Some(window);
            self.control.push_back(unsequenced(HostBody::Credit(pb::Credit { bytes: grant })));
        }
    }
}

/// A span of time that passes only while it counts (on the driver's monotonic clock): the
/// wait for a kernel's hello counts only while the engine takes output, so that a kernel whose
/// hello waits in the pseudoterminal for a daemon is not given up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Countdown {
    /// What is left, as of `since` or of the last pause.
    left: Duration,
    /// Since when it counts, while it does.
    since: Option<Duration>,
}

impl Countdown {
    fn new(length: Duration) -> Self {
        Self { left: length, since: None }
    }

    /// Lets time pass up to `now`: it counts from now on while `counting`, and keeps what is
    /// left when it stops.
    fn update(&mut self, now: Duration, counting: bool) {
        match (self.since, counting) {
            (None, true) => self.since = Some(now),
            (Some(since), false) => {
                self.left = self.left.saturating_sub(now.saturating_sub(since));
                self.since = None;
            }
            _ => {}
        }
    }

    /// When it runs out, while it counts.
    fn deadline(&self) -> Option<Duration> {
        self.since.map(|since| since + self.left)
    }

    fn expired(&self, now: Duration) -> bool {
        self.deadline().is_some_and(|deadline| now >= deadline)
    }
}

/// One piece of the scanned pseudoterminal stream, waiting for the emulator (spec §5.2: every
/// marker takes effect at its exact byte position).
#[derive(Debug)]
enum Piece {
    /// Bytes for the emulator.
    Vt(Vec<u8>),
    /// A sequence the scanner took out of the stream here.
    Marker(vt::Marker),
}

/// The stream the emulator's lines go to now (spec §4.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sink {
    /// The kernel's start-up output (spec §4.4 item 7).
    Startup,
    /// A run's output.
    Run(RunId),
    /// Output while no run is in progress: background bursts (spec §4.5 rule 2).
    Background,
}

/// How the kernel session runs (spec §4.2).
enum Mode {
    /// Not launched, or a Full- or Prompt-level launch whose kernel has not been spawned yet.
    Unset,
    /// Raw level: the session is one run, `None` for a kernel whose integration did not come
    /// up and that has no fallback run (it stays without a level).
    Raw(Option<RunId>),
    /// Full level: the kernel channel.
    Full(Box<full::Full>),
    /// Prompt level: the shell's prompt markers.
    Prompt(Box<prompt::Prompt>),
}

/// The echo of text typed into a Prompt-level shell (`engine_prompt.rs`), dropped from the
/// output: blank lines before it, then each line that ends with the next typed line (it may
/// hold the prompt before it, or a continuation prompt). The first line that does not is
/// output, and nothing more is dropped: output is never taken for an echo that differs from
/// what was typed. For a shell without an execute marker (cmd, PowerShell) the run's own output
/// starts at its echo (`attribute`): lines before it belong to the stream before (a line typed
/// ahead that ran first), and the echo is waited for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Echo {
    /// No echo is expected.
    None,
    /// The typed lines whose echo has not been seen, in order.
    Waiting {
        /// The lines as the shell shows them.
        lines: VecDeque<String>,
        /// One was seen.
        seen: bool,
        /// The run whose output starts at the first echo.
        attribute: Option<RunId>,
    },
    /// The echo's last line was longer than one output line: its continuations are dropped
    /// too.
    Continuing,
}

/// What became of an output event with an echo expected.
enum EchoFate {
    /// It is output.
    Output,
    /// It is the echo: dropped.
    Dropped,
    /// It is the first echo of this run, whose output starts after it: dropped.
    Attribute(RunId),
    /// It starts with the echo, and the rest of it (the row after the echo's last row) is
    /// output; with the run whose output starts there.
    Split(console_terminal::OutputLine, Option<RunId>),
}

/// Which bytes of the terminal stream are shown text, as opposed to escape sequences, and the
/// last shown bytes: a Prompt-level shell's quiet gate and continuation prompt
/// (`engine_prompt.rs`). The console host's own sequences (its cursor-position query, cursor
/// moves, modes) are not shown text.
#[derive(Debug, Default)]
struct Shown {
    state: Escape,
    tail: VecDeque<u8>,
    /// Shown bytes so far.
    count: u64,
}

/// Where [`Shown`] is in an escape sequence.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Escape {
    #[default]
    Ground,
    /// After ESC.
    Esc,
    /// After ESC and intermediate bytes.
    Intermediate,
    /// In a CSI sequence.
    Csi,
    /// In a string sequence (OSC, DCS, SOS, PM, APC).
    Text,
    /// After ESC in a string sequence.
    TextEsc,
}

/// How many shown bytes [`Shown`] keeps.
const SHOWN_TAIL: usize = 32;

/// Whether `byte`, outside an escape sequence, is shown text: a printable character (or a byte
/// of one), a line break, a tab, a backspace.
fn is_shown(byte: u8) -> bool {
    matches!(byte, 0x08..=0x0a | 0x0d | 0x20..=0x7e | 0x80..=0xff)
}

impl Shown {
    /// Takes the next bytes of the stream; whether any of them is shown text (a printable
    /// character, a line break, a tab, a backspace).
    ///
    /// Text between escape sequences is taken a run at a time (every byte of output passes
    /// here): the run's shown bytes are counted, and its last ones join the tail. Escape
    /// sequences go byte by byte.
    fn feed(&mut self, bytes: &[u8]) -> bool {
        let mut shown = false;
        let mut at = 0;
        while at < bytes.len() {
            if self.state == Escape::Ground {
                let end = bytes[at..]
                    .iter()
                    .position(|&byte| byte == 0x1b)
                    .map_or(bytes.len(), |n| at + n);
                shown |= self.take_text(&bytes[at..end]);
                if end < bytes.len() {
                    self.state = Escape::Esc;
                    at = end + 1;
                } else {
                    at = end;
                }
                continue;
            }
            self.state = Self::step(self.state, bytes[at]);
            at += 1;
        }
        shown
    }

    /// A run of bytes outside escape sequences, without ESC: whether any of them is shown.
    fn take_text(&mut self, run: &[u8]) -> bool {
        let count = run.iter().filter(|&&byte| is_shown(byte)).count();
        if count == 0 {
            return false;
        }
        self.count += count as u64;
        // The run's last shown bytes, at most a tail's worth, in order.
        let mut last: Vec<u8> =
            run.iter().rev().copied().filter(|&byte| is_shown(byte)).take(SHOWN_TAIL).collect();
        last.reverse();
        self.tail.extend(last);
        while self.tail.len() > SHOWN_TAIL {
            self.tail.pop_front();
        }
        true
    }

    /// The state after `byte` inside an escape sequence (not [`Escape::Ground`], which
    /// [`Shown::feed`] takes a run at a time).
    fn step(state: Escape, byte: u8) -> Escape {
        match (state, byte) {
            (Escape::Ground, 0x1b) => Escape::Esc,
            (Escape::Ground, _) => Escape::Ground,
            (Escape::Esc, b'[') => Escape::Csi,
            (Escape::Esc, b']' | b'P' | b'X' | b'^' | b'_') => Escape::Text,
            (Escape::Esc | Escape::Intermediate, 0x20..=0x2f) => Escape::Intermediate,
            (Escape::Esc | Escape::Intermediate, _) => Escape::Ground,
            (Escape::Csi, 0x40..=0x7e) => Escape::Ground,
            (Escape::Csi, _) => Escape::Csi,
            (Escape::Text, 0x07) => Escape::Ground,
            (Escape::Text, 0x1b) => Escape::TextEsc,
            (Escape::Text, _) => Escape::Text,
            (Escape::TextEsc, b'\\') => Escape::Ground,
            (Escape::TextEsc, _) => Escape::Text,
        }
    }

    /// Whether the last shown bytes are `text`, blanks at the end of either aside (the console
    /// host may move the cursor over trailing blanks instead of writing them).
    fn ends_with(&self, text: &str) -> bool {
        self.ends_with_bytes(text.as_bytes())
    }

    /// [`Shown::ends_with`] for bytes.
    fn ends_with_bytes(&self, text: &[u8]) -> bool {
        let text = text.trim_ascii_end();
        let blanks = self.tail.iter().rev().take_while(|&&byte| byte == b' ').count();
        let shown = self.tail.len() - blanks;
        shown >= text.len() && self.tail.iter().take(shown).skip(shown - text.len()).eq(text)
    }

    /// Whether everything shown since the count was `since` is carriage returns (at most the
    /// bytes kept): the cursor went back to the start of its row, and nothing new shows.
    fn only_carriage_returns_since(&self, since: u64) -> bool {
        let Ok(n) = usize::try_from(self.count.saturating_sub(since)) else { return false };
        n <= self.tail.len() && self.tail.iter().rev().take(n).all(|&byte| byte == b'\r')
    }

    /// The last line of what was shown since the count was `since` (at most the bytes kept),
    /// without blanks at its end.
    fn line_since(&self, since: u64) -> Vec<u8> {
        let n = usize::try_from(self.count.saturating_sub(since)).unwrap_or(usize::MAX);
        let shown: Vec<u8> =
            self.tail.iter().skip(self.tail.len().saturating_sub(n)).copied().collect();
        let start =
            shown.iter().rposition(|&byte| byte == b'\r' || byte == b'\n').map_or(0, |at| at + 1);
        shown[start..].trim_ascii_end().to_vec()
    }
}

/// How long after the last Ctrl-C key a run that ends still ends `Interrupted` by it, whatever
/// its status *(tunable)*.
const CTRL_C_WINDOW: Duration = Duration::from_secs(1);

/// The exit statuses of a program that Ctrl-C ended: POSIX 128 + SIGINT, and the console host's
/// STATUS_CONTROL_C_EXIT (0xC000013A) as a signed code.
const CTRL_C_EXITS: [i32; 2] = [130, -1_073_741_510];

/// The Ctrl-C keys written into a run (spec §3.5: Ctrl-C reaches the program like any key).
/// Many programs take Ctrl-C and go on (a REPL, an editor, a pager, `ssh`), so a Ctrl-C key
/// makes the run `Interrupted` (spec §4.4 item 5: the host decides, as it wrote the key) only
/// when the run's status says a Ctrl-C ended it, or when the run ended within
/// [`CTRL_C_WINDOW`] of the last Ctrl-C key with no other key after it, whatever its status (a
/// program that catches SIGINT, prints a summary, and exits 0 or 1, such as Linux `ping`; cmd,
/// which reports none). Otherwise the reported status stands.
#[derive(Debug, Default, Clone, Copy)]
struct CtrlC {
    /// A Ctrl-C key was written into the run.
    typed: bool,
    /// When the last one was, while no other key followed it: the time of the engine's next
    /// tick after it (input carries no time of the driver's monotonic clock), `pending` until
    /// then.
    last: Option<Duration>,
    pending: bool,
}

impl CtrlC {
    /// `event` was written as bytes that are a Ctrl-C key (`key`) or not.
    fn written(&mut self, event: &console_domain::input::InputEvent, key: bool) {
        use console_domain::input::{InputEvent, KeyAction};
        if key {
            self.typed = true;
            self.pending = true;
            return;
        }
        // Another key, text, or paste; not a key release, a mouse, or a focus event.
        let other = match event {
            InputEvent::Key(key) => key.action != KeyAction::Release,
            InputEvent::Text(_) | InputEvent::Paste(_) => true,
            InputEvent::Mouse(_) | InputEvent::Focus(_) => false,
        };
        if other {
            self.last = None;
            self.pending = false;
        }
    }

    /// The engine ticked at `now`: the time of a Ctrl-C key written since the last tick.
    fn tick(&mut self, now: Duration) {
        if self.pending {
            self.pending = false;
            self.last = Some(now);
        }
    }

    /// Whether a Ctrl-C key ended the run, which ended at `now` with `exit` (see [`CtrlC`]).
    fn ended_the_run(self, exit: Option<i32>, now: Duration) -> bool {
        let status = exit.is_some_and(|code| CTRL_C_EXITS.contains(&code));
        let soon =
            self.pending || self.last.is_some_and(|at| now.saturating_sub(at) <= CTRL_C_WINDOW);
        self.typed && (status || soon)
    }
}

/// Whether `bytes` hold Ctrl-C as the terminal sends it: the byte 0x03, or a win32-input-mode
/// key-down record of it (character 3; ADR-111).
fn ctrl_c(bytes: &[u8]) -> bool {
    bytes.contains(&0x03)
        || bytes.split(|&byte| byte == 0x1b).any(|sequence| {
            let Some(record) = sequence.strip_prefix(b"[").and_then(|s| s.strip_suffix(b"_"))
            else {
                return false;
            };
            let fields: Vec<&[u8]> = record.split(|&byte| byte == b';').collect();
            fields.len() >= 4 && fields[2] == b"3" && fields[3] == b"1"
        })
}

/// `line` starts with the echo of `typed`, padded with blanks to the end of a row, and the
/// next row's text is part of it as one wrapped line (PSReadLine pads a redrawn line with blanks
/// to the margin, and the console host then continues in a wrapped row): the text after the
/// echo, as a line of its own. The echo must start the line, or follow one of `anchors` (the
/// prompt's last line, the continuation prompt) and nothing else. `None` otherwise, and when
/// the blanks after the echo do not end a row of `cols` cells.
fn after_padded_echo(
    line: &console_terminal::OutputLine,
    typed: &str,
    cols: u16,
    anchors: &[Vec<u8>],
) -> Option<console_terminal::OutputLine> {
    let at = line.text.find(typed)?;
    let before = line.text[..at].trim_end().as_bytes();
    if !before.is_empty() && !anchors.iter().any(|anchor| !anchor.is_empty() && anchor == before) {
        return None;
    }
    let end = at + typed.len();
    let rest = &line.text[end..];
    let start = end + (rest.len() - rest.trim_start_matches(' ').len());
    if start == end || start == line.text.len() || cols == 0 {
        return None;
    }
    let width = |text: &str, wide: bool| text.chars().count() * if wide { 2 } else { 1 };
    let cells: usize = line
        .runs
        .iter()
        .map(|run| {
            let (from, to) = (run.start as usize, (run.start + run.len) as usize);
            if to <= start {
                usize::from(run.cells)
            } else if from < start {
                width(&line.text[from..start], run.wide)
            } else {
                0
            }
        })
        .sum();
    if !cells.is_multiple_of(usize::from(cols)) {
        return None;
    }
    let runs = line
        .runs
        .iter()
        .filter(|run| (run.start + run.len) as usize > start)
        .map(|run| {
            let (from, to) = ((run.start as usize).max(start), (run.start + run.len) as usize);
            let cells = if from == run.start as usize {
                run.cells
            } else {
                u16::try_from(width(&line.text[from..to], run.wide)).unwrap_or(u16::MAX)
            };
            console_terminal::StyleRun {
                start: u32::try_from(from - start).unwrap_or(u32::MAX),
                len: u32::try_from(to - from).unwrap_or(u32::MAX),
                cells,
                ..*run
            }
        })
        .collect();
    Some(console_terminal::OutputLine {
        text: line.text[start..].to_owned(),
        runs,
        continues: line.continues,
    })
}

/// What the live run's programs reported for display (spec §5.6): kept per run, sent with the
/// screen updates when it changed.
#[derive(Debug, Default)]
struct Live {
    title: Option<String>,
    cwd: Option<EnvPath>,
    title_changed: bool,
    cwd_changed: bool,
    /// The run used the alternate screen (spec §3.5, §5.4).
    alternate: bool,
}

/// The live machinery of one kernel session (see the module documentation).
pub struct Engine<S: VtScreen> {
    kernel_session: KernelSessionId,
    /// The release channel of the daemon that started the host; only a daemon of this
    /// channel is served.
    channel: Channel,
    host_version: String,
    /// The wall clock, as of the last call that passed it: for timestamps only.
    now: Timestamp,
    /// The driver's monotonic clock as of the last [`Engine::tick`]: for measurements only.
    mono: Duration,
    // --- the kernel ---------------------------------------------------------------------
    kernel: KernelPhase,
    launched: bool,
    /// The level the launch asked for.
    requested: KernelLevel,
    /// The launch's execution environment: the kernel's directories are paths there (spec
    /// §13.4).
    env: ExecEnv,
    /// How a WSL2 kernel runs, as the driver found when it started it ([`Engine::wsl_kernel`]);
    /// its `kernel_hello` says so (host 1.3).
    wsl: Option<WslKernel>,
    /// The kernel was lost, not exited ([`Engine::kernel_lost`]).
    lost: Option<LostReason>,
    /// The run a Full or Prompt kernel becomes if its integration does not come up (the
    /// launch's `raw_run`, host 1.1); without one it never falls back to Raw level.
    fallback_run: Option<RunId>,
    mode: Mode,
    /// The kernel's working directory as last known: the launch's, then what the kernel
    /// reported over its channel (validated).
    cwd: Option<EnvPath>,
    size: TerminalSize,
    emulator: Option<Emulator<S>>,
    exit: Option<KernelExit>,
    eof: bool,
    handed: HandedRun,
    input_order: InputSequence,
    encoder: InputEncoder,
    hello_timeout: Duration,
    // --- the pseudoterminal stream ----------------------------------------------------------
    scanner: MarkerScanner,
    pending: VecDeque<Piece>,
    /// Bytes of the first pending piece the emulator has taken.
    pending_taken: usize,
    // --- attribution -------------------------------------------------------------------------
    sink: Sink,
    /// The index of the next line of the current stream.
    next_line: u64,
    /// A clear here marks nothing new (spec §5.3): the last line of the current stream is a
    /// "cleared here" marker, or a background burst has no line yet.
    after_marker: bool,
    /// Background bursts numbered so far.
    bursts: u64,
    /// The number of the current burst, once it has a line.
    burst: Option<u64>,
    /// Background bytes arrived since the last boundary.
    burst_open: bool,
    /// Background bytes arrived since the last tick.
    background_fed: bool,
    silence: Countdown,
    /// Lines held while a Prompt-level shell draws its prompt: dropped with the prompt, or
    /// released as output when no prompt follows (`engine_prompt.rs`).
    held: Option<Vec<OutputEvent>>,
    /// A Prompt-level shell's echo of typed text, dropped from the output.
    echo: Echo,
    /// Shown text of the stream, for a Prompt-level shell.
    shown: Shown,
    // --- reliable messages ----------------------------------------------------------------
    next_seq: u64,
    unacked: VecDeque<Reliable>,
    unacked_bytes: u64,
    /// The sequence number of the next reliable message to send on this connection.
    send_next: u64,
    unsent_bytes: u64,
    // --- the daemon connection ------------------------------------------------------------
    epoch: u64,
    conn: Option<Conn>,
    /// Input credit of earlier connections whose bytes are not written yet.
    old_input_held: u64,
    // --- live screen (the driver's monotonic clock) -----------------------------------------
    live: Live,
    screen_dirty: bool,
    last_screen: Option<Duration>,
    sync_since: Option<Duration>,
    // --- OSC 52 writes (host 1.2, spec §12.2) ----------------------------------------------
    /// Which writes the daemon's verdict on the current connection lets through.
    clipboard: host::ClipboardGate,
    /// Writes let through, in order, as they go on the wire, with their payload lengths: they
    /// wait for a ready connection of 1.2 and the daemon's credit. Under allow every write is
    /// reported; of the writes the credit does not cover yet only one waits, the newest
    /// ([`Self::report_clipboard`]).
    clipboard_out: VecDeque<(common_pb::ClipboardWrite, u64)>,
    // --- CROP (host 1.3, `engine_crop.rs`) -----------------------------------------------------
    crop: crop::CropState,
    actions: VecDeque<Action>,
}

impl<S: VtScreen> std::fmt::Debug for Engine<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("kernel_session", &self.kernel_session)
            .field("kernel", &self.kernel)
            .field("next_seq", &self.next_seq)
            .field("unacked_bytes", &self.unacked_bytes)
            .field("connected", &self.conn.is_some())
            .finish_non_exhaustive()
    }
}

impl<S: VtScreen> Engine<S> {
    /// The engine of a new session host for `kernel_session`, started by the daemon of
    /// `channel` (a daemon of another channel is refused at its `hello_ack`); `host_version` is
    /// what its `hello` names.
    #[must_use]
    pub fn new(
        kernel_session: KernelSessionId,
        channel: Channel,
        host_version: impl Into<String>,
    ) -> Self {
        Self {
            kernel_session,
            channel,
            host_version: host_version.into(),
            now: Timestamp(0),
            mono: Duration::ZERO,
            kernel: KernelPhase::NotLaunched,
            launched: false,
            requested: KernelLevel::Raw,
            env: ExecEnv::Host,
            wsl: None,
            lost: None,
            fallback_run: None,
            mode: Mode::Unset,
            cwd: None,
            size: TerminalSize::clamped(80, 24),
            emulator: None,
            exit: None,
            eof: false,
            handed: HandedRun::new(),
            input_order: InputSequence::default(),
            encoder: InputEncoder::new(),
            hello_timeout: full::HELLO_TIMEOUT,
            scanner: MarkerScanner::default()
                .with_extra_osc(osc::EXTRA_OSC)
                .with_osc_limit(osc::CLIPBOARD_OSC, osc::CLIPBOARD_OSC_LIMIT),
            pending: VecDeque::new(),
            pending_taken: 0,
            sink: Sink::Startup,
            next_line: 0,
            after_marker: false,
            bursts: 0,
            burst: None,
            burst_open: false,
            background_fed: false,
            silence: Countdown::new(BACKGROUND_GAP),
            held: None,
            echo: Echo::None,
            shown: Shown::default(),
            next_seq: 1,
            unacked: VecDeque::new(),
            unacked_bytes: 0,
            send_next: 1,
            unsent_bytes: 0,
            epoch: 0,
            conn: None,
            old_input_held: 0,
            live: Live::default(),
            screen_dirty: false,
            last_screen: None,
            sync_since: None,
            clipboard: host::ClipboardGate::new(),
            clipboard_out: VecDeque::new(),
            crop: crop::CropState::default(),
            actions: VecDeque::new(),
        }
    }

    /// How long a Full-level kernel has to say hello, and a Prompt-level shell to show its first
    /// prompt, before the session falls back (spec §4.2); [`full::HELLO_TIMEOUT`] unless set. It
    /// counts only while the engine takes output, and only for a launch with a fallback run.
    pub fn set_hello_timeout(&mut self, timeout: Duration) {
        self.hello_timeout = timeout;
    }

    // --- queries ----------------------------------------------------------------------------

    /// What a (re)connecting daemon learns first (spec §6.8).
    #[must_use]
    pub fn status(&self) -> HostStatus {
        HostStatus {
            kernel_session: self.kernel_session,
            launched: self.launched,
            next_seq: self.next_seq,
            size: self.size,
            run: self.handed.in_progress(),
            last_input_seq: self.input_order.last(),
        }
    }

    /// Where the kernel is.
    #[must_use]
    pub fn kernel(&self) -> KernelPhase {
        self.kernel
    }

    /// The level the session runs at once it is known: the one achieved, Prompt or Raw after a
    /// fallback (spec §4.2). `None` before the launch, while a Full- or Prompt-level kernel
    /// starts, and for one whose integration did not come up without a fallback run.
    #[must_use]
    pub fn level(&self) -> Option<KernelLevel> {
        match &self.mode {
            Mode::Unset => None,
            Mode::Raw(run) => run.map(|_| KernelLevel::Raw),
            Mode::Full(full) => full.is_ready().then_some(KernelLevel::Full),
            Mode::Prompt(prompt) => prompt.is_ready().then_some(KernelLevel::Prompt),
        }
    }

    /// Encoded bytes of reliable messages not yet acknowledged (spec §10.3 budget).
    #[must_use]
    pub fn unacked_bytes(&self) -> u64 {
        self.unacked_bytes
    }

    /// The emulator, while the kernel lives.
    #[must_use]
    pub fn emulator(&self) -> Option<&Emulator<S>> {
        self.emulator.as_ref()
    }

    /// Whether the emulator may take the next piece now: the budget allows it, and no run's
    /// end waits for the kernel's `finished` (nothing after an end marker is attributed before
    /// the run's end is reported).
    fn may_feed(&self) -> bool {
        self.kernel == KernelPhase::Running
            && self.emulator.is_some()
            && self.unsent_bytes == 0
            && self.unacked_bytes + MAX_PENDING_BYTES as u64 <= HOST_UNACKED_BUDGET
            && !self.awaiting_finished()
    }

    /// Whether the engine takes pseudoterminal bytes now (see "Budget" in the module
    /// documentation). While it does not, the driver stops reading the pseudoterminal.
    #[must_use]
    pub fn wants_pty_output(&self) -> bool {
        self.may_feed() && self.pending.is_empty() && !self.eof
    }

    /// The session is over: the kernel ended (or was never launched and the daemon ended the
    /// session) and the daemon has acknowledged everything. The host may exit.
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.kernel == KernelPhase::Ended && self.unacked.is_empty()
    }

    /// The run whose screen is live: a Raw run once named, a Full run between its start and
    /// end markers, or a Prompt run from its typing to its prompt.
    fn live_run(&self) -> Option<RunId> {
        match &self.mode {
            Mode::Unset => None,
            Mode::Raw(run) => *run,
            Mode::Full(full) => full.live_run(),
            Mode::Prompt(prompt) => prompt.live_run(),
        }
    }

    /// When [`Engine::tick`] has something to do next, if anything, on the driver's monotonic
    /// clock (see [`Engine::tick`]): output that waited for the messages before it to be sent
    /// (at once, once they are), a live-screen update that the coalescing interval or a
    /// synchronized update holds back, the end of a background burst, or the end of a wait for
    /// the kernel. A time that has passed (zero, when no screen was sent yet) means at once.
    ///
    /// The first matters for interactive output: a read that holds a run's last line and the
    /// prompt after it stops at the line's message until that is sent, and the rest of the read
    /// (the prompt's input marker, which ends the run) must not wait for the daemon's next
    /// message (its acknowledgement comes with its next flush, up to a second later).
    #[must_use]
    pub fn next_deadline(&self) -> Option<Duration> {
        let held_back = !self.pending.is_empty() && self.may_feed();
        let mut deadlines = vec![held_back.then_some(self.mono), self.screen_deadline()];
        if self.kernel == KernelPhase::Running {
            if self.burst_open {
                deadlines.push(self.silence.deadline());
            }
            match &self.mode {
                Mode::Full(full) => deadlines.extend(full.deadlines()),
                Mode::Prompt(prompt) => deadlines.extend(prompt.deadlines()),
                Mode::Unset | Mode::Raw(_) => {}
            }
        }
        deadlines.into_iter().flatten().min()
    }

    fn screen_deadline(&self) -> Option<Duration> {
        let conn = self.conn.as_ref()?;
        let run = self.live_run()?;
        let pending = self.screen_dirty || conn.needs_full;
        if self.kernel != KernelPhase::Running
            || conn.phase != Phase::Ready
            || !conn.watch.may_send(run)
            || !conn.screen_parts.is_empty()
            || !pending
        {
            return None;
        }
        let interval = Duration::from_millis(SCREEN_INTERVAL_MS);
        let mut deadline = self.last_screen.map_or(Duration::ZERO, |last| last + interval);
        if let Some(since) = self.sync_since {
            deadline = deadline.max(since + Duration::from_millis(SYNC_TIMEOUT_MS));
        }
        Some(deadline)
    }

    // --- the daemon connection --------------------------------------------------------------

    /// The `hello` with which the host opens every new daemon connection (spec §6.3, §7.2;
    /// `docs/protocols/host.md` "Connection"), as a frame. The driver writes it to the new
    /// connection and hands the connection's first message to [`Engine::hello_answered`].
    #[must_use]
    pub fn hello(&self) -> Frame {
        let hello =
            handshake::hello(ClientKind::Host, &self.host_version, host::HOST_SUPPORTED, &[]);
        unsequenced(HostBody::Hello(hello))
    }

    /// A new daemon connection answered [`Engine::hello`] with `answer` (spec §6.3, §6.8).
    ///
    /// A `hello_ack` of a host protocol version this host speaks, from a daemon of the host's
    /// own release channel, makes the new connection the current one: an earlier connection is
    /// dropped as by [`Engine::disconnected`], and `status` and the input window are queued.
    /// Anything else is refused and changes nothing: the current connection, if there is one,
    /// keeps the session, so a probe, a daemon of another channel, or one that refuses this host
    /// never disconnects the daemon that is connected. The driver closes the refused connection.
    pub fn hello_answered(&mut self, answer: pb::DaemonMessage) -> Result<(), ProtocolError> {
        let ack = match answer.body {
            Some(DaemonBody::HelloAck(ack)) => ack,
            Some(DaemonBody::Error(error)) => return Err(ProtocolError::Remote(error.into())),
            _ => return Err(ProtocolError::Unexpected("a daemon message before its hello_ack")),
        };
        let accepted = handshake::check_ack(&ack, host::HOST_SUPPORTED)?;
        if accepted.channel != self.channel {
            return Err(ProtocolError::WrongChannel {
                expected: self.channel.clone(),
                got: accepted.channel,
            });
        }
        if !self.crop_accepts(accepted.negotiated) {
            return Err(ProtocolError::Unexpected(
                "a daemon below host protocol 1.3 while a CROP message waits",
            ));
        }
        tracing::info!(negotiated = %accepted.negotiated, "connected to a daemon");
        self.disconnected();
        self.epoch += 1;
        let status = pb::HostStatus::from(&self.status());
        let mut conn = Conn::new(self.epoch, host::supports_clipboard(accepted.negotiated));
        conn.paths = host::supports_paths(accepted.negotiated);
        self.crop_connected(accepted.negotiated);
        conn.control.push_back(unsequenced(HostBody::Status(status)));
        if self.old_input_held == 0 {
            conn.open_input_window();
        }
        self.conn = Some(conn);
        Ok(())
    }

    /// The daemon connection ended. Reliable messages stay for the next one; input of this
    /// connection that still waits to be written keeps the next input window closed. The
    /// daemon's clipboard verdict is forgotten: a write not sent yet waits for the next
    /// connection's verdict (host.md "Clipboard (1.2)").
    pub fn disconnected(&mut self) {
        if let Some(conn) = self.conn.take()
            && let Some(window) = conn.input
        {
            self.old_input_held += window.held();
        }
        self.clipboard.connection_changed();
        // Of the writes not sent, the newest waits for the next verdict: with no verdict heard
        // the gate holds it, and a newer write it holds already wins.
        let unsent = std::mem::take(&mut self.clipboard_out);
        if let Some((wire, _)) = unsent.into_iter().next_back()
            && self.clipboard.held().is_none()
            && let Ok(write) = ClipboardWrite::try_from(wire)
        {
            let _ = self.clipboard.write(write);
        }
    }

    /// Handles one message from the daemon of the current connection (after its accepted
    /// `hello_ack`); `len` is its payload length on the wire. On error the driver closes the
    /// connection.
    pub fn receive(
        &mut self,
        message: pb::DaemonMessage,
        len: u64,
        now: Timestamp,
    ) -> Result<(), ProtocolError> {
        self.now = now;
        let phase = self
            .conn
            .as_ref()
            .map(|conn| conn.phase)
            .ok_or(ProtocolError::Unexpected("a message without a connection"))?;
        let body = message.body.ok_or(ProtocolError::Unexpected("a message without a body"))?;
        let result = match (phase, body) {
            (_, DaemonBody::Error(error)) => Err(ProtocolError::Remote(error.into())),
            (Phase::Ack | Phase::Ready, DaemonBody::Credit(credit)) => {
                if let Some(conn) = self.conn.as_mut() {
                    conn.credit.receive(credit.bytes)?;
                }
                Ok(())
            }
            (Phase::Ack, DaemonBody::Ack(ack)) => self.first_ack(ack.through_seq),
            (Phase::Ready, DaemonBody::Ack(ack)) => self.later_ack(ack.through_seq),
            (Phase::Ready, DaemonBody::Input(input)) => self.input(input, len),
            (Phase::Ready, DaemonBody::Complete(complete)) => {
                self.complete(host::CompletionQuery::try_from(complete)?);
                Ok(())
            }
            (Phase::Ready, body @ (DaemonBody::TranslatePath(_) | DaemonBody::ResolveLink(_)))
                if self.conn.as_ref().is_some_and(|conn| conn.paths) =>
            {
                self.path_question(body)
            }
            (Phase::Ack | Phase::Ready, DaemonBody::ClipboardDecision(decision)) => {
                if self.conn.as_ref().is_some_and(|conn| conn.clipboard) {
                    self.clipboard_verdict(host::clipboard_verdict(&decision));
                    Ok(())
                } else {
                    Err(ProtocolError::Unexpected("clipboard_decision below host protocol 1.2"))
                }
            }
            (
                Phase::Ready,
                body @ (DaemonBody::Launch(_)
                | DaemonBody::SubmitRun(_)
                | DaemonBody::Resize(_)
                | DaemonBody::Interrupt(_)
                | DaemonBody::Terminate(_)
                | DaemonBody::Kill(_)
                | DaemonBody::WatchScreen(_)),
            ) => self.command(HostCommand::try_from(body)?),
            _ => Err(ProtocolError::Unexpected("a daemon message out of turn")),
        };
        // An acknowledgement may have made room in the budget.
        self.drain();
        result
    }

    fn acked_through(&self) -> u64 {
        self.unacked.front().map_or(self.next_seq, |entry| entry.seq) - 1
    }

    fn bad_ack(&self, through_seq: u64) -> ProtocolError {
        ProtocolError::BadAck { through_seq, acked: self.acked_through(), sent: self.send_next }
    }

    /// The daemon's first `ack` on a connection: what its store holds. Everything after it is
    /// sent again, in order.
    fn first_ack(&mut self, through_seq: u64) -> Result<(), ProtocolError> {
        if through_seq < self.acked_through() || through_seq >= self.send_next {
            return Err(self.bad_ack(through_seq));
        }
        self.drop_acked(through_seq);
        self.send_next = through_seq + 1;
        self.unsent_bytes = self.unacked.iter().map(|entry| entry.len).sum();
        if let Some(conn) = self.conn.as_mut() {
            conn.phase = Phase::Ready;
        }
        Ok(())
    }

    fn later_ack(&mut self, through_seq: u64) -> Result<(), ProtocolError> {
        if through_seq >= self.send_next {
            return Err(self.bad_ack(through_seq));
        }
        self.drop_acked(through_seq);
        Ok(())
    }

    fn drop_acked(&mut self, through_seq: u64) {
        self.crop_acked(through_seq);
        while self.unacked.front().is_some_and(|entry| entry.seq <= through_seq) {
            if let Some(entry) = self.unacked.pop_front() {
                self.unacked_bytes -= entry.len;
            }
        }
    }

    fn input(&mut self, input: pb::Input, len: u64) -> Result<(), ProtocolError> {
        let Some(conn) = self.conn.as_mut() else { return Ok(()) };
        let epoch = conn.epoch;
        let window = conn
            .input
            .as_mut()
            .ok_or(ProtocolError::Unexpected("input before the host opened its window"))?;
        window.received(len)?;
        let HostCommand::Input { run, seq, event } =
            HostCommand::try_from(DaemonBody::Input(input))?
        else {
            return Err(ProtocolError::Unexpected("input"));
        };
        event.validate().map_err(|_| ProtocolError::Unexpected("an invalid input event"))?;
        let credit = WriteCredit { epoch, bytes: len };
        match host::input_consumption(&mut self.input_order, &self.handed, run, seq) {
            Consumption::WhenWritten if self.kernel == KernelPhase::Running => {
                let fate = match &mut self.mode {
                    // Spec §4.4 item 4, K-0: a Full run's live input is written only after its
                    // start marker; until then it waits here, not as type-ahead. A Prompt run's
                    // waits until its text is typed.
                    Mode::Full(kernel) => kernel.input_for(run, event, credit),
                    Mode::Prompt(kernel) => kernel.input_for(run, event, credit),
                    _ => full::InputFate::Write(event),
                };
                match fate {
                    full::InputFate::Write(event) => self.write_input(&event, credit),
                    full::InputFate::Held => {}
                    full::InputFate::Dropped => self.written(credit),
                }
            }
            _ => self.written(credit),
        }
        Ok(())
    }

    /// Writes an input event with the terminal's modes as of the last byte fed (spec §5.5,
    /// ADR-105); its credit returns once written, or now if it writes nothing. The run in
    /// progress keeps account of the Ctrl-C keys written into it (see [`CtrlC`]).
    fn write_input(&mut self, event: &console_domain::input::InputEvent, credit: WriteCredit) {
        let modes = self.emulator.as_ref().map(Emulator::modes).unwrap_or_default();
        let bytes = self.encoder.encode(event, &modes);
        if !bytes.is_empty() {
            let key = ctrl_c(&bytes);
            if let Some(keys) = self.run_ctrl_c() {
                keys.written(event, key);
            }
        }
        if bytes.is_empty() {
            self.written(credit);
        } else {
            self.actions.push_back(Action::Write { bytes, credit: Some(credit) });
        }
    }

    /// The account of Ctrl-C keys of the run in progress, if one has started.
    fn run_ctrl_c(&mut self) -> Option<&mut CtrlC> {
        match &mut self.mode {
            Mode::Full(full) => full.ctrl_c(),
            Mode::Prompt(prompt) => prompt.ctrl_c(),
            Mode::Unset | Mode::Raw(_) => None,
        }
    }

    fn command(&mut self, command: HostCommand) -> Result<(), ProtocolError> {
        match command {
            HostCommand::Launch { launch, size, raw_run } => self.launch(launch, size, raw_run),
            HostCommand::SubmitRun { run, text } => self.submit_run(run, &text),
            HostCommand::Input { .. } => Err(ProtocolError::Unexpected("input")),
            HostCommand::Resize(size) => {
                self.resize(size);
                Ok(())
            }
            HostCommand::Interrupt(run) => {
                if self.kernel == KernelPhase::Running {
                    match &mut self.mode {
                        Mode::Raw(Some(raw)) if *raw == run => {
                            self.actions.push_back(Action::Interrupt);
                        }
                        Mode::Full(full) => match full.interrupt(run) {
                            full::InterruptFate::Write => self.actions.push_back(Action::Interrupt),
                            full::InterruptFate::Withdraw => self.withdraw(),
                            full::InterruptFate::Held | full::InterruptFate::Ignored => {}
                        },
                        // A run not typed yet is withdrawn: nothing reaches the shell.
                        Mode::Prompt(prompt) => match prompt.interrupt(run) {
                            full::InterruptFate::Write => self.actions.push_back(Action::Interrupt),
                            full::InterruptFate::Withdraw => self.withdraw_prompt_run(),
                            full::InterruptFate::Held | full::InterruptFate::Ignored => {}
                        },
                        _ => {}
                    }
                }
                Ok(())
            }
            HostCommand::Terminate => {
                self.end(Action::Terminate);
                Ok(())
            }
            HostCommand::Kill => {
                self.end(Action::Kill);
                Ok(())
            }
            HostCommand::WatchScreen { run, watch } => {
                let live = self.live_run();
                if let Some(conn) = self.conn.as_mut() {
                    conn.watch.watch(run, watch);
                    let watched = live.is_some_and(|live| conn.watch.may_send(live));
                    if !watched || (watch && live == Some(run)) {
                        // Parts of an earlier update are superseded: by nothing, or by the
                        // reset that a new watch starts with (spec §7.4 kind 3).
                        conn.screen_parts.clear();
                        conn.needs_full = watched;
                    }
                }
                Ok(())
            }
        }
    }

    /// `submit_run` (spec §3.6, §4.4; host.md "Resume after a daemon restart"): a repetition of
    /// the run handed over last is ignored (also the fallback run, which the host started
    /// itself); a Full kernel gets it over its channel, a Prompt kernel typed at its prompt; a
    /// Raw-level kernel takes none.
    fn submit_run(&mut self, run: RunId, text: &str) -> Result<(), ProtocolError> {
        let mut probe = self.handed;
        if probe.submit(run) == Ok(Submission::AlreadyHandedOver) {
            return Ok(());
        }
        if self.kernel == KernelPhase::Ended {
            tracing::debug!(%run, "submit_run after the kernel ended; ignored");
            return Ok(());
        }
        match &self.mode {
            Mode::Raw(_) => Err(ProtocolError::Unexpected("submit_run for a Raw-level kernel")),
            Mode::Unset => Err(ProtocolError::Unexpected("submit_run before the kernel is ready")),
            Mode::Full(_) => self.submit_full(run, text),
            Mode::Prompt(_) => self.submit_prompt(run, text),
        }
    }

    /// The kernel fell back to Raw level (spec §4.2; host.md "Fallback to Raw level"): it is its
    /// fallback run from now on, which starts at once, with the screen as it is (it shows what
    /// the shell waits for); everything from here on is its output.
    fn start_fallback_run(&mut self, run: RunId) {
        // Nothing was handed over before (the kernel never was ready), so this executes.
        let _ = self.handed.submit(run);
        self.mode = Mode::Raw(Some(run));
        self.set_sink(Sink::Run(run));
        self.screen_starts();
        self.screen_dirty = true;
        let cwd = self.cwd.clone();
        // Nothing was typed ahead of it that a kernel discarded.
        let at = self.now;
        self.push_event(&HostEvent::RunStarted { run, at, cwd, type_ahead_discarded: 0 });
    }

    fn launch(
        &mut self,
        launch: LaunchSpec,
        size: TerminalSize,
        raw_run: Option<RunId>,
    ) -> Result<(), ProtocolError> {
        if self.kernel != KernelPhase::NotLaunched {
            return Err(ProtocolError::Unexpected("a second launch"));
        }
        self.launched = true;
        self.size = size;
        self.requested = launch.level;
        self.env = launch.env.clone();
        match (launch.level, raw_run) {
            (KernelLevel::Raw, Some(run)) => {
                // Nothing was handed over before the first launch, so this executes.
                let _ = self.handed.submit(run);
                self.mode = Mode::Raw(Some(run));
                self.sink = Sink::Run(run);
            }
            // The conversion of `launch` guarantees a run for a Raw-level kernel.
            (KernelLevel::Raw, None) => {
                return Err(ProtocolError::Unexpected("a Raw-level launch without its run"));
            }
            (KernelLevel::Full | KernelLevel::Prompt, fallback_run) => {
                self.fallback_run = fallback_run;
                self.mode = Mode::Unset;
                self.sink = Sink::Startup;
            }
        }
        match Emulator::new(size.cols(), size.rows(), vt::ScreenOptions::default()) {
            Ok(emulator) => self.emulator = Some(emulator),
            Err(error) => {
                tracing::warn!(%error, "the emulator could not be created");
                self.kernel = KernelPhase::Ended;
                if let Mode::Raw(Some(run)) = self.mode {
                    self.handed.finished(run);
                }
                self.push_event(&HostEvent::SpawnFailed(FailureReason::Other));
                return Ok(());
            }
        }
        self.cwd.clone_from(&launch.cwd);
        self.kernel = KernelPhase::Spawning;
        self.actions.push_back(Action::Spawn { launch, size });
        Ok(())
    }

    fn resize(&mut self, size: TerminalSize) {
        if !self.prompt_holds_resize(size) {
            self.apply_resize(size);
        }
    }

    /// The emulator and the pseudoterminal take `size`.
    fn apply_resize(&mut self, size: TerminalSize) {
        self.size = size;
        if let Some(emulator) = self.emulator.as_mut() {
            emulator.resize(size.cols(), size.rows());
            self.collect();
            self.screen_dirty = true;
        }
        if matches!(self.kernel, KernelPhase::Spawning | KernelPhase::Running) {
            self.actions.push_back(Action::Resize(size));
        }
        self.prompt_resized();
    }

    fn end(&mut self, action: Action) {
        match self.kernel {
            KernelPhase::NotLaunched => {
                tracing::info!("the daemon ended the session before launching a kernel");
                self.kernel = KernelPhase::Ended;
            }
            KernelPhase::Spawning | KernelPhase::Running => self.actions.push_back(action),
            KernelPhase::Ended => {}
        }
    }

    /// The input bytes of an [`Action::Write`] were written: its credit returns to the daemon
    /// of its connection, or, for an earlier connection, no longer keeps the input window
    /// closed.
    pub fn written(&mut self, credit: WriteCredit) {
        let current = self.conn.as_ref().is_some_and(|conn| conn.epoch == credit.epoch);
        if current {
            if let Some(conn) = self.conn.as_mut()
                && let Some(window) = conn.input.as_mut()
            {
                conn.credit_to_return += window.consumed(credit.bytes);
            }
            return;
        }
        self.old_input_held = self.old_input_held.saturating_sub(credit.bytes);
        if self.old_input_held == 0
            && let Some(conn) = self.conn.as_mut()
            && conn.input.is_none()
        {
            conn.open_input_window();
        }
    }

    // --- outgoing ---------------------------------------------------------------------------

    /// Whether [`Engine::poll_message`] would return a message now.
    #[must_use]
    pub fn has_message(&self) -> bool {
        let Some(conn) = self.conn.as_ref() else { return false };
        if !conn.control.is_empty() || (conn.input.is_some() && conn.credit_to_return > 0) {
            return true;
        }
        if conn.phase != Phase::Ready {
            return false;
        }
        let fits = |len: u64| conn.credit.available() >= len;
        if conn.clipboard && self.clipboard_out.front().is_some_and(|(_, len)| fits(*len)) {
            return true;
        }
        if conn.screen_parts.front().is_some_and(|(_, len)| fits(*len)) {
            return true;
        }
        self.unacked.get(self.unsent_index()).is_some_and(|entry| !entry.data || fits(entry.len))
    }

    fn unsent_index(&self) -> usize {
        let first = self.unacked.front().map_or(self.next_seq, |entry| entry.seq);
        // `send_next` never falls below the first unacknowledged sequence number.
        (self.send_next - first) as usize
    }

    /// The next frame for the daemon, if one may be sent now: control first, then returned
    /// input credit, then a clipboard write, live-screen parts, and reliable messages within
    /// the daemon's credit. The driver writes it as it is; a reliable message is the same frame
    /// every time it is sent.
    pub fn poll_message(&mut self) -> Option<Frame> {
        let index = self.unsent_index();
        let conn = self.conn.as_mut()?;
        if let Some(frame) = conn.control.pop_front() {
            return Some(frame);
        }
        if conn.input.is_some() && conn.credit_to_return > 0 {
            let bytes = std::mem::take(&mut conn.credit_to_return);
            return Some(unsequenced(HostBody::Credit(pb::Credit { bytes })));
        }
        if conn.phase != Phase::Ready {
            return None;
        }
        if conn.clipboard
            && let Some((_, len)) = self.clipboard_out.front()
            && conn.credit.try_spend(*len)
            && let Some((wire, _)) = self.clipboard_out.pop_front()
        {
            // Data, never resent: seq 0 (host.md "Clipboard (1.2)").
            return Some(unsequenced(HostBody::ClipboardWrite(wire)));
        }
        if let Some((_, len)) = conn.screen_parts.front()
            && conn.credit.try_spend(*len)
        {
            return conn.screen_parts.pop_front().map(|(frame, _)| frame);
        }
        let entry = self.unacked.get(index)?;
        if entry.data && !conn.credit.try_spend(entry.len) {
            return None;
        }
        self.send_next += 1;
        self.unsent_bytes -= entry.len;
        Some(entry.frame.clone())
    }

    /// The next action for the driver.
    pub fn poll_action(&mut self) -> Option<Action> {
        self.actions.pop_front()
    }

    fn push_event(&mut self, event: &HostEvent) {
        self.crop_before_event(event);
        self.push_reliable(HostBody::from(event));
        self.crop_after_event(event);
    }

    /// A path or link question (host 1.3): a WSL2 kernel that runs through its agent answers it
    /// from inside its distribution ([`Action::Translate`], [`Action::Resolve`]); every other
    /// session answers UNAVAILABLE at once (`docs/protocols/host.md` "Paths and links (1.3)": the
    /// daemon translates host paths and resolves host links itself).
    fn path_question(&mut self, body: DaemonBody) -> Result<(), ProtocolError> {
        let through_agent = self.kernel == KernelPhase::Running
            && self.wsl.as_ref().is_some_and(|wsl| wsl.fallback.is_none());
        let epoch = self.conn.as_ref().map_or(0, |conn| conn.epoch);
        let answer = match body {
            DaemonBody::TranslatePath(question) => {
                let query = host::PathQuery::try_from(question)?;
                if through_agent {
                    self.actions.push_back(Action::Translate { epoch, query });
                    return Ok(());
                }
                let answer =
                    host::PathAnswer { req: query.req, resolution: host::Resolution::Unavailable };
                HostBody::PathTranslated(pb::PathTranslated::try_from(&answer)?)
            }
            DaemonBody::ResolveLink(question) => {
                let query = host::LinkQuery::try_from(question)?;
                if through_agent {
                    self.actions.push_back(Action::Resolve { epoch, query });
                    return Ok(());
                }
                let answer =
                    host::LinkAnswer { req: query.req, resolution: host::Resolution::Unavailable };
                HostBody::LinkResolved(pb::LinkResolved::try_from(&answer)?)
            }
            _ => return Err(ProtocolError::Unexpected("not a path or link question")),
        };
        if let Some(conn) = self.conn.as_mut() {
            conn.control.push_back(unsequenced(answer));
        }
        Ok(())
    }

    /// The answer to the [`Action::Translate`] of `epoch`. An answer for an earlier connection
    /// is dropped (its daemon is gone, or stopped waiting); one that cannot be encoded is sent
    /// as UNAVAILABLE.
    pub fn path_answered(&mut self, epoch: u64, answer: host::PathAnswer) {
        let req = answer.req;
        let body = pb::PathTranslated::try_from(&answer).unwrap_or_else(|error| {
            tracing::debug!(%error, "a path answer could not be encoded");
            pb::PathTranslated { req, resolution: pb::Resolution::Unavailable as i32, path: None }
        });
        self.path_reply(epoch, HostBody::PathTranslated(body));
    }

    /// The answer to the [`Action::Resolve`] of `epoch`; as [`Engine::path_answered`]. A
    /// resolution that is not a local file of this machine goes out as NONE
    /// (`host::LinkAnswer`'s encoding).
    pub fn link_answered(&mut self, epoch: u64, answer: host::LinkAnswer) {
        let req = answer.req;
        let body = pb::LinkResolved::try_from(&answer).unwrap_or_else(|error| {
            tracing::debug!(%error, "a link answer could not be encoded");
            pb::LinkResolved {
                req,
                resolution: pb::Resolution::Unavailable as i32,
                path: None,
                host_path: None,
            }
        });
        self.path_reply(epoch, HostBody::LinkResolved(body));
    }

    fn path_reply(&mut self, epoch: u64, body: HostBody) {
        match self.conn.as_mut() {
            Some(conn) if conn.epoch == epoch => conn.control.push_back(unsequenced(body)),
            _ => tracing::debug!("an answer for an earlier daemon connection was dropped"),
        }
    }

    fn push_reliable(&mut self, body: HostBody) {
        let data = host::host_message_uses_credit(&body);
        let seq = self.next_seq;
        let (frame, len) = frame(&pb::HostMessage { seq, body: Some(body) });
        self.push_frame(seq, frame, len, data);
    }

    /// Queues the frame of the reliable message `seq` (the next one), of `len` payload bytes;
    /// `data` when it counts against the daemon's credit.
    fn push_frame(&mut self, seq: u64, frame: Frame, len: u64, data: bool) {
        debug_assert_eq!(seq, self.next_seq);
        self.next_seq += 1;
        self.unacked_bytes += len;
        self.unsent_bytes += len;
        self.unacked.push_back(Reliable { seq, frame, len, data });
    }

    // --- the kernel -------------------------------------------------------------------------

    /// The kernel of [`Action::Spawn`] runs (spec §6.6). `integration` says how the driver set
    /// up its integration (`console_kernel::plan`): `None` for a Raw-level launch, and for one
    /// the driver could not integrate (no bootstrap plan for the program, spec §4.2: the
    /// session then falls back to Raw level); a Full-level launch may get a Prompt-level
    /// integration (cmd.exe and Git Bash have no Full level).
    pub fn spawned(&mut self, now: Timestamp, integration: Option<Integration>) {
        self.now = now;
        if self.kernel != KernelPhase::Spawning {
            return;
        }
        self.kernel = KernelPhase::Running;
        match self.mode {
            Mode::Raw(Some(run)) => {
                let cwd = self.cwd.clone();
                // A Raw-level kernel's one run follows no other: nothing was typed ahead of it.
                self.push_event(&HostEvent::RunStarted {
                    run,
                    at: now,
                    cwd,
                    type_ahead_discarded: 0,
                });
            }
            _ => match (self.requested, integration) {
                (KernelLevel::Full, Some(Integration::Full(channel))) => self.start_full(channel),
                (KernelLevel::Full | KernelLevel::Prompt, Some(Integration::Prompt(markers))) => {
                    self.start_prompt(markers, false);
                }
                _ => self.fall_back("the kernel was started without its integration"),
            },
        }
    }

    /// The kernel of [`Action::Spawn`] could not be started (spec §6.6 `Failed`).
    pub fn spawn_failed(&mut self, reason: FailureReason, now: Timestamp) {
        self.now = now;
        if self.kernel != KernelPhase::Spawning {
            return;
        }
        self.kernel = KernelPhase::Ended;
        self.emulator = None;
        if let Mode::Raw(Some(run)) = self.mode {
            self.handed.finished(run);
        }
        self.push_event(&HostEvent::SpawnFailed(reason));
    }

    /// The pseudoterminal transport's own start-up sequences, which came before the program's
    /// first byte (`console_pty::PtyReader::take_startup_noise`; ConPTY's `CSI 1 t`, `CSI c`,
    /// `CSI ? 1004 h`, `CSI ? 9001 h`). They reach the emulator first, so that the modes they set
    /// are in effect (focus reports, win32-input-mode: ADR-105, ADR-111) and their device
    /// attributes query is answered at once (ADR-111: unanswered, the console host takes the
    /// program's first answer for its own); they never become output of any stream (spec §5.8
    /// item 3).
    pub fn transport_start(&mut self, bytes: &[u8]) {
        let Some(emulator) = self.emulator.as_mut() else { return };
        emulator.feed_all(bytes);
        let replies = emulator.take_replies();
        drop(emulator.take_output());
        if !replies.is_empty() && self.kernel == KernelPhase::Running {
            self.actions.push_back(Action::Write { bytes: replies, credit: None });
        }
    }

    /// Feeds the next pseudoterminal bytes, in order, and returns how many were taken: all of
    /// them, or none while [`Engine::wants_pty_output`] is false. Taken bytes are scanned at
    /// once and reach the emulator as the budget allows.
    pub fn pty_output(&mut self, bytes: &[u8], now: Timestamp) -> usize {
        self.now = now;
        if bytes.is_empty() || !self.wants_pty_output() {
            return 0;
        }
        let (scanner, pending) = (&mut self.scanner, &mut self.pending);
        for chunk in scanner.feed(bytes) {
            match chunk {
                Chunk::Vt(vt) => match pending.back_mut() {
                    Some(Piece::Vt(last)) => last.extend_from_slice(vt),
                    _ => pending.push_back(Piece::Vt(vt.to_vec())),
                },
                Chunk::Marker(marker) => pending.push_back(Piece::Marker(marker)),
            }
        }
        self.drain();
        bytes.len()
    }

    /// The pseudoterminal's output ended: what is still pending reaches the emulator, and the
    /// lines still on the screen become output of the current stream once the kernel's exit is
    /// known too (spec §5.3 "When the run ends").
    pub fn pty_closed(&mut self, now: Timestamp) {
        self.now = now;
        if self.eof {
            return;
        }
        self.eof = true;
        // An unterminated sequence at the very end is terminal data (no byte is lost).
        let tail = self.scanner.finish();
        if !tail.vt.is_empty() {
            self.pending.push_back(Piece::Vt(tail.vt));
        }
        self.drain();
    }

    /// The kernel process ended with `exit` (spec §6.6 `Ended`). The session ends once its
    /// output has ended too.
    pub fn kernel_exited(&mut self, exit: KernelExit, now: Timestamp) {
        self.now = now;
        self.exit.get_or_insert(exit);
        self.maybe_end();
    }

    /// The kernel was lost (spec §6.6 `Lost`, §6.8): its pseudoterminal is gone with no exit to
    /// report, as when a WSL2 kernel's agent goes away because the VM stopped. The session ends
    /// once its output has ended, like an exit, with `kernel_lost` (host 1.3), or, while the
    /// daemon connection (or with none the last one) is below 1.3, with `kernel_exited` and an
    /// unknown exit, which every daemon reads.
    pub fn kernel_lost(&mut self, reason: LostReason, now: Timestamp) {
        self.now = now;
        if self.exit.is_none() {
            self.lost = Some(reason);
            self.exit = Some(KernelExit::Unknown);
        }
        self.maybe_end();
    }

    /// How the WSL2 kernel of [`Action::Spawn`] runs, as the driver found when it started it:
    /// through its agent as a user, or in fallback mode and why (spec §6.10). The driver tells
    /// it before [`Engine::spawned`]; the kernel's `kernel_hello` carries it (host 1.3), and a
    /// kernel that runs through its agent answers path and link questions through it
    /// ([`Action::Translate`], [`Action::Resolve`]). Ignored for a kernel on the host.
    pub fn wsl_kernel(&mut self, wsl: WslKernel) {
        if matches!(self.env, ExecEnv::Wsl { .. }) {
            self.wsl = Some(wsl);
        }
    }

    /// Ends the session once the kernel exited, its output ended, and every piece of it was
    /// taken: the rows on the screen are the last lines of the current stream, a run without its
    /// end marker ends Interrupted (spec §4.5 rule 3), then `kernel_exited`.
    fn maybe_end(&mut self) {
        if self.kernel != KernelPhase::Running || !self.eof || !self.pending.is_empty() {
            return;
        }
        let Some(exit) = self.exit else { return };
        // Lines held for a prompt that never came are output.
        self.release_held();
        if let Some(emulator) = self.emulator.as_mut() {
            if matches!(self.sink, Sink::Run(_)) && emulator.modes().alt_screen {
                self.live.alternate = true;
            }
            let events = emulator.finish_run();
            drop(emulator.take_replies());
            self.push_lines(events);
        }
        self.kernel = KernelPhase::Ended;
        match &mut self.mode {
            Mode::Raw(Some(run)) => {
                let run = *run;
                self.handed.finished(run);
            }
            Mode::Full(_) => self.end_full_run_at_exit(),
            Mode::Prompt(_) => self.end_prompt_run_at_exit(),
            Mode::Raw(None) | Mode::Unset => {}
        }
        self.emulator = None;
        let at = self.now;
        match self.lost {
            // A daemon below 1.3 cannot read `kernel_lost`; the lost kernel reads to it as one
            // that exited with an unknown status.
            Some(reason) if self.crop_carried() => {
                let event = HostEvent::KernelLost { reason, at };
                self.push_only_1_3(&event);
            }
            _ => self.push_event(&HostEvent::KernelExited { exit, at }),
        }
    }

    /// Takes the pending pieces as far as the budget allows: bytes into the emulator, markers
    /// at their position.
    fn drain(&mut self) {
        while self.may_feed() {
            let Some(front) = self.pending.front() else { break };
            if let Piece::Vt(bytes) = front {
                let len = bytes.len();
                let Some(emulator) = self.emulator.as_mut() else { break };
                let from = self.pending_taken;
                let used = emulator.feed(&bytes[from..]);
                let shown = self.shown.feed(&bytes[from..from + used]);
                self.pending_taken += used;
                if self.pending_taken >= len {
                    self.pending.pop_front();
                    self.pending_taken = 0;
                }
                // A Prompt-level run typed and waiting for its echo is no background burst: its
                // screen stays whole until the echo says whose lines they are.
                let typed = matches!(self.echo, Echo::Waiting { attribute: Some(_), .. });
                match self.sink {
                    Sink::Run(_) if emulator.modes().alt_screen => self.live.alternate = true,
                    Sink::Background if !typed => {
                        self.burst_open = true;
                        self.background_fed = true;
                    }
                    _ => {}
                }
                if shown {
                    // Before the lines it produced: it may decide what the held lines are.
                    self.prompt_shown();
                }
                self.collect();
                self.screen_dirty = true;
            } else if let Some(Piece::Marker(marker)) = self.pending.pop_front() {
                self.marker(marker);
            }
        }
        self.maybe_end();
    }

    /// An OSC 7711 at its position: a boundary of the kernel's level, or removed (spec §4.3,
    /// §4.9; logged at debug level, never with its content).
    fn kernel_marker(&mut self, payload: &str) {
        let marker = Marker::parse_payload(payload.as_bytes()).ok();
        match &self.mode {
            Mode::Full(_) => self.full_marker(marker),
            Mode::Prompt(_) => self.prompt_marker(marker),
            Mode::Unset | Mode::Raw(_) => {
                tracing::debug!("a kernel marker that is no boundary was removed");
            }
        }
    }

    /// A sequence the scanner took out, at its position (spec §5.6). None of them is ever
    /// answered, and none can open a file or invoke an action (spec §12.2).
    fn marker(&mut self, marker: vt::Marker) {
        match marker {
            vt::Marker::Osc { number: CONSOLE_OSC, payload } => self.kernel_marker(&payload),
            vt::Marker::Osc7 { uri } => {
                let cwd = match self.env {
                    ExecEnv::Host => osc::osc7_cwd(&uri),
                    ExecEnv::Wsl { .. } => {
                        osc::osc7_text(&uri).and_then(|text| kernel_path(&self.env, &text))
                    }
                };
                if let Some(cwd) = cwd {
                    self.report(Report::Cwd(cwd));
                }
            }
            vt::Marker::Osc { number: osc::CLIPBOARD_OSC, payload } => self.clipboard(&payload),
            vt::Marker::Osc { number, payload } => {
                if let Some(report) = osc::report(number, &payload) {
                    self.report(report);
                }
            }
            vt::Marker::Apc { payload } => match vt::graphics::classify(&payload) {
                vt::graphics::Graphics::Rejected(medium) => {
                    tracing::debug!(
                        ?medium,
                        "a kitty graphics command that names a source was rejected"
                    );
                }
                vt::graphics::Graphics::Discarded | vt::graphics::Graphics::NotGraphics => {
                    tracing::trace!("an APC was removed; images are not shown yet (spec §9.4)");
                }
            },
            // OSC 133 never makes boundaries of a session's runs (spec §4.3, §4.10).
            vt::Marker::Osc133 { .. } => {
                tracing::trace!("a sequence Console does not use yet was removed");
            }
            vt::Marker::Oversized { dropped, .. } => {
                tracing::debug!(dropped, "an oversized sequence was removed");
            }
        }
    }

    /// An OSC 52 at its position (spec §5.6, §12.2): a read is denied and never answered; a
    /// write is reported, held for the daemon's verdict, or dropped after a deny
    /// ([`host::ClipboardGate`]).
    fn clipboard(&mut self, payload: &str) {
        let write = match osc::clipboard(payload) {
            Some(osc::Clipboard::Write(write)) => write,
            Some(osc::Clipboard::Read) => {
                tracing::debug!("a clipboard read was denied");
                return;
            }
            None => {
                tracing::debug!("a malformed or oversized clipboard request was removed");
                return;
            }
        };
        let write = ClipboardWrite {
            run: self.live_run(),
            clipboard: write.clipboard,
            primary: write.primary,
            text: write.text,
        };
        match self.clipboard.write(write) {
            Some(write) => self.report_clipboard(&write),
            None if self.clipboard.verdict() == Some(ClipboardVerdict::Deny) => {
                tracing::debug!("a clipboard write was denied for this kernel session");
            }
            None => tracing::debug!("a clipboard write is held for the daemon's verdict"),
        }
    }

    /// The daemon's verdict on this kernel session's OSC 52 writes (`clipboard_decision`): the
    /// write held for it is reported after an allow, or as the next question after an
    /// undecided; after a deny none is, and a write not sent yet is dropped.
    fn clipboard_verdict(&mut self, verdict: ClipboardVerdict) {
        if verdict == ClipboardVerdict::Deny {
            self.clipboard_out.clear();
        }
        if let Some(write) = self.clipboard.heard(verdict) {
            self.report_clipboard(&write);
        }
    }

    /// Queues `write` for the daemon after the writes before it (host.md "Clipboard (1.2)":
    /// under allow every write is reported). The writes the daemon's credit covers now stay;
    /// of the ones beyond, only the newest waits: `write` replaces a write that waits for
    /// credit. A program that writes in a loop thus holds at most a window's worth and one more.
    fn report_clipboard(&mut self, write: &ClipboardWrite) {
        let wire = common_pb::ClipboardWrite::from(write);
        let len = host_message(HostBody::ClipboardWrite(wire.clone())).encoded_len() as u64;
        let available = self
            .conn
            .as_ref()
            .filter(|conn| conn.clipboard)
            .map_or(0, |conn| conn.credit.available());
        let mut covered = 0u64;
        let keep = self
            .clipboard_out
            .iter()
            .take_while(|(_, len)| {
                covered += len;
                covered <= available
            })
            .count();
        self.clipboard_out.truncate(keep);
        self.clipboard_out.push_back((wire, len));
    }

    /// A title or directory a program reported: it belongs to the live run's display (spec
    /// §4.10, §5.6); outside a run nobody shows it. A directory in a Prompt-level shell's prompt
    /// becomes the kernel's own once that prompt counts as the shell's (unverified, like
    /// everything at that level; `engine_prompt.rs`).
    fn report(&mut self, report: Report) {
        // A directory of the host (OSC 9;9) is none of a WSL2 kernel's (spec §13.4).
        if let Report::Cwd(cwd) = &report
            && cwd.exec_env() != self.env
        {
            return;
        }
        if let (Mode::Prompt(prompt), Report::Cwd(cwd)) = (&mut self.mode, &report)
            && prompt.drawing()
        {
            prompt.prompt_cwd(cwd.clone());
            return;
        }
        if self.live_run().is_none() {
            return;
        }
        match report {
            Report::Title(title) => {
                self.live.title = Some(title);
                self.live.title_changed = true;
            }
            Report::Cwd(cwd) => {
                self.live.cwd = Some(cwd);
                self.live.cwd_changed = true;
            }
        }
        self.screen_dirty = true;
    }

    /// Takes what the emulator produced: lines into reliable messages, replies into a write.
    fn collect(&mut self) {
        let Some(emulator) = self.emulator.as_mut() else { return };
        let events = emulator.take_output();
        let replies = emulator.take_replies();
        if !replies.is_empty() && self.kernel == KernelPhase::Running {
            self.actions.push_back(Action::Write { bytes: replies, credit: None });
        }
        self.push_lines(events);
    }

    /// A boundary in the stream (spec §5.3): the rows still on the screen are the last lines
    /// of the current stream, and the screen is cleared for the next one, modes kept.
    fn boundary(&mut self, next: Sink) {
        let events = self.finish_screen();
        self.push_lines(events);
        self.set_sink(next);
    }

    /// The rest of the screen as output, the screen cleared (`Emulator::finish_run`).
    fn finish_screen(&mut self) -> Vec<OutputEvent> {
        let Some(emulator) = self.emulator.as_mut() else { return Vec::new() };
        let events = emulator.finish_run();
        let replies = emulator.take_replies();
        if !replies.is_empty() && self.kernel == KernelPhase::Running {
            self.actions.push_back(Action::Write { bytes: replies, credit: None });
        }
        events
    }

    /// Lines from now on go to `sink`, from its first line; a background burst ends.
    fn set_sink(&mut self, sink: Sink) {
        self.sink = sink;
        self.next_line = 0;
        self.after_marker = matches!(sink, Sink::Background);
        self.burst = None;
        self.burst_open = false;
        self.background_fed = false;
    }

    /// Puts lines into `output` messages of about [`STREAM_TARGET_LEN`] bytes, with consecutive
    /// line indexes, in the current stream (spec §4.5, §7.2, §7.4 kind 2). A background burst
    /// gets its number with its first line.
    ///
    /// A clear of the display or the scrollback (spec §5.3) becomes a "cleared here" marker
    /// line at its position; consecutive clears with no line between them are one marker. At
    /// the start of a run or of the start-up output it says that rows were erased before they
    /// became output; before the first line of a background burst it marks nothing (a burst of
    /// a clear alone would be noise).
    ///
    /// Each line goes to its wire form at once (`convert::wire_segments`: a plain line is moved
    /// there without a copy).
    fn push_lines(&mut self, events: Vec<OutputEvent>) {
        // While a Prompt-level shell draws its prompt the lines wait (`engine_prompt.rs`).
        if let Some(held) = self.held.as_mut() {
            held.extend(events);
            return;
        }
        let mut lines = Vec::new();
        for event in events {
            match self.is_echo(&event) {
                EchoFate::Output => {}
                EchoFate::Dropped => continue,
                EchoFate::Attribute(run) => {
                    // What came before the echo belongs to the stream before it.
                    self.emit_lines(std::mem::take(&mut lines));
                    self.set_sink(Sink::Run(run));
                    continue;
                }
                EchoFate::Split(rest, attribute) => {
                    if let Some(run) = attribute {
                        self.emit_lines(std::mem::take(&mut lines));
                        self.set_sink(Sink::Run(run));
                    }
                    convert::wire_segments(rest, &mut lines);
                    self.after_marker = false;
                    continue;
                }
            }
            match event {
                OutputEvent::Line(line) => {
                    convert::wire_segments(line, &mut lines);
                    self.after_marker = false;
                }
                OutputEvent::Cleared if !self.after_marker => {
                    lines.push(common_pb::Line::from(&LogicalLine::cleared()));
                    self.after_marker = true;
                }
                OutputEvent::Cleared => {}
            }
        }
        self.emit_lines(lines);
    }

    /// Lines held while a prompt was drawn are output after all (no prompt followed).
    fn release_held(&mut self) {
        if let Some(held) = self.held.take() {
            self.push_lines(held);
        }
    }

    /// `lines`, in their wire form, as `output` messages of the current stream (see
    /// [`Engine::push_lines`]).
    fn emit_lines(&mut self, lines: Vec<common_pb::Line>) {
        if lines.is_empty() {
            return;
        }
        let stream = match self.sink {
            Sink::Startup => OutputStream::Startup,
            Sink::Run(run) => OutputStream::Run(run),
            Sink::Background => {
                let burst = match self.burst {
                    Some(burst) => burst,
                    None => {
                        self.bursts += 1;
                        self.burst = Some(self.bursts);
                        self.bursts
                    }
                };
                OutputStream::Background(burst)
            }
        };
        // The lines of the message being filled, each encoded once as it joins
        // (`host::push_output_line`); the message's frame is built around them.
        let mut batch = BytesMut::with_capacity(STREAM_TARGET_LEN + 1024);
        let mut batch_len = 0usize;
        let mut first = self.next_line;
        for wire in lines {
            // The line, its field tag, and its length prefix.
            let len = wire.encoded_len() + 4;
            if batch_len + len > STREAM_TARGET_LEN && !batch.is_empty() {
                self.push_output(stream, first, &batch);
                batch.clear();
                first = self.next_line;
                batch_len = 0;
            }
            host::push_output_line(&wire, &mut batch);
            batch_len += len;
            self.next_line += 1;
        }
        if !batch.is_empty() {
            self.push_output(stream, first, &batch);
        }
    }

    /// What `event` is with an echo of typed text expected (see [`Echo`]); the expectation
    /// moves on with it.
    fn is_echo(&mut self, event: &OutputEvent) -> EchoFate {
        let cols = self.size.cols();
        let (expected, seen, attribute) = match &mut self.echo {
            Echo::None => return EchoFate::Output,
            Echo::Continuing => {
                let line = matches!(event, OutputEvent::Line(_));
                if !matches!(event, OutputEvent::Line(line) if line.continues) {
                    self.echo = Echo::None;
                }
                return if line { EchoFate::Dropped } else { EchoFate::Output };
            }
            Echo::Waiting { lines, seen, attribute } => (lines, seen, attribute),
        };
        let blank = |seen: bool| if seen { EchoFate::Output } else { EchoFate::Dropped };
        let line = match event {
            OutputEvent::Cleared => return blank(*seen),
            OutputEvent::Line(line) if line.text.trim().is_empty() => return blank(*seen),
            OutputEvent::Line(line) => line,
        };
        let echo = expected.front().is_some_and(|typed| line.text.trim_end().ends_with(typed));
        let split = if echo {
            None
        } else {
            let anchors = match &self.mode {
                Mode::Prompt(prompt) => prompt.echo_anchors(),
                _ => Vec::new(),
            };
            expected.front().and_then(|typed| after_padded_echo(line, typed, cols, &anchors))
        };
        if let Some(rest) = split {
            expected.pop_front();
            *seen = true;
            let attribute = attribute.take();
            if expected.is_empty() {
                self.echo = Echo::None;
            }
            return EchoFate::Split(rest, attribute);
        }
        if !echo {
            tracing::debug!("a line after the typing is not the echo of the typed text: output");
            // A run whose output starts at its echo waits for it: this line belongs to the
            // stream before (a line typed ahead ran first). Otherwise nothing more is dropped.
            if attribute.is_none() {
                self.echo = Echo::None;
            }
            return EchoFate::Output;
        }
        expected.pop_front();
        *seen = true;
        let fate = attribute.take().map_or(EchoFate::Dropped, EchoFate::Attribute);
        if line.continues {
            self.echo = Echo::Continuing;
        } else if expected.is_empty() {
            self.echo = Echo::None;
        }
        fate
    }

    /// A reliable `output` message of `stream` from line `first_line` on, whose lines are
    /// encoded in `lines` (`host::push_output_line`).
    fn push_output(&mut self, stream: OutputStream, first_line: u64, lines: &[u8]) {
        use pb::output_stream::Stream;
        let stream = match stream {
            OutputStream::Run(run) => Stream::Run(run.to_wire()),
            OutputStream::Startup => Stream::Startup(true),
            OutputStream::Background(burst) => Stream::BackgroundBurst(burst),
        };
        let stream = pb::OutputStream { stream: Some(stream) };
        let at_ms = self.now.0;
        let seq = self.next_seq;
        // The message fits one frame (see `frame`): it closes before the line that would take it
        // past `STREAM_TARGET_LEN`, and a single line is far below the limit.
        let (frame, len) = host::output_frame(seq, &stream, first_line, lines, at_ms)
            .expect("an output message fits one frame");
        self.push_frame(seq, frame, len, true);
    }

    // --- timers and the live screen -----------------------------------------------------------

    /// Lets time pass: takes pending output the budget now allows, ends a background burst
    /// after [`BACKGROUND_GAP`] of silence, gives up on a kernel that did not start in time,
    /// and produces the next live-screen update when one is due (see
    /// [`Engine::next_deadline`]).
    ///
    /// `now` is the driver's monotonic clock: the time since an origin of its choice, which it
    /// keeps for the engine's life (the session host: its start). It is not the wall clock, so
    /// that a change of the wall clock neither holds nor hurries anything (spec §5.3).
    pub fn tick(&mut self, now: Duration) {
        self.mono = now;
        if let Some(keys) = self.run_ctrl_c() {
            keys.tick(now);
        }
        self.drain();
        if self.kernel == KernelPhase::Running {
            let taking = self.wants_pty_output();
            if self.background_fed {
                self.background_fed = false;
                self.silence = Countdown::new(BACKGROUND_GAP);
            }
            if self.burst_open {
                self.silence.update(now, taking);
                if self.silence.expired(now) {
                    // The burst ends; the next background byte starts a new one.
                    self.boundary(Sink::Background);
                }
            }
            self.full_timers(now, taking);
            self.prompt_timers(now, taking);
            self.drain();
        }
        self.screen_tick(now);
    }

    fn screen_tick(&mut self, now: Duration) {
        let Some(run) = self.live_run() else { return };
        if self.kernel != KernelPhase::Running {
            return;
        }
        let Some(conn) = self.conn.as_mut() else { return };
        if conn.phase != Phase::Ready
            || !conn.watch.may_send(run)
            || !conn.screen_parts.is_empty()
            || !(self.screen_dirty || conn.needs_full)
        {
            return;
        }
        if self
            .last_screen
            .is_some_and(|last| now < last + Duration::from_millis(SCREEN_INTERVAL_MS))
        {
            return;
        }
        let Some(emulator) = self.emulator.as_mut() else { return };
        if emulator.modes().synchronized_update {
            let since = *self.sync_since.get_or_insert(now);
            if now.saturating_sub(since) < Duration::from_millis(SYNC_TIMEOUT_MS) {
                return;
            }
            emulator.end_synchronized_update();
        }
        self.sync_since = None;
        let live = &mut self.live;
        let update = if conn.needs_full {
            let (cols, rows) = emulator.size();
            let full = vt::ScreenUpdate {
                size: (cols, rows),
                full: true,
                rows: (0..rows).map(|row| (row, emulator.row(row))).collect(),
                cursor: emulator.cursor(),
                modes: emulator.modes(),
            };
            // The emulator's record of what was published follows this state, so the next
            // update is relative to it.
            drop(emulator.take_screen_update());
            full
        } else {
            match emulator.take_screen_update() {
                Some(update) => update,
                // Only the title or the directory changed.
                None if live.title_changed || live.cwd_changed => vt::ScreenUpdate {
                    size: emulator.size(),
                    full: false,
                    rows: Vec::new(),
                    cursor: emulator.cursor(),
                    modes: emulator.modes(),
                },
                None => {
                    self.screen_dirty = false;
                    return;
                }
            }
        };
        let title = (update.full || live.title_changed).then(|| live.title.clone()).flatten();
        let cwd = (update.full || live.cwd_changed).then(|| live.cwd.clone()).flatten();
        (live.title_changed, live.cwd_changed) = (false, false);
        let domain = convert::screen_update(run, self.size, &update, title, cwd);
        for part in convert::screen_parts(&domain) {
            conn.screen_parts.push_back(frame(&host_message(HostBody::Screen(part))));
        }
        conn.needs_full = false;
        self.screen_dirty = false;
        self.last_screen = Some(now);
    }

    /// A run's screen is no longer live: parts of an update not sent yet are dropped (the run's
    /// output is what counts now).
    fn screen_ends(&mut self) {
        if let Some(conn) = self.conn.as_mut() {
            conn.screen_parts.clear();
        }
        self.screen_dirty = false;
        self.sync_since = None;
    }

    /// A new run's screen is live: the first update for it is a reset.
    fn screen_starts(&mut self) {
        self.live = Live::default();
        if let Some(conn) = self.conn.as_mut() {
            conn.screen_parts.clear();
            conn.needs_full = true;
        }
    }
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "engine_full_tests.rs"]
mod full_tests;

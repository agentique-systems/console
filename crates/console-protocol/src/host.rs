//! The daemon ↔ session host protocol (spec §6.3): versions, typed messages, the reliable
//! sequence that lets a restarted daemon resume (spec §6.8, §10.2, §10.4), and credit-based
//! flow control in both directions (spec §6.5).
//!
//! The schema is `proto/console/host/v1/host.proto` ([`pb`]); its header describes the
//! connection, reliability, and flow-control rules that the helpers here implement.

use console_domain::clipboard::{ClipboardVerdict, ClipboardWrite};
use console_domain::completion::{
    CompletionRequest, CompletionSource, Completions, KernelCompletion,
};
use console_domain::env::{EnvPath, ExecEnv};
use console_domain::ids::{AssetId, ItemId, KernelSessionId, RunId};
use console_domain::input::InputEvent;
use console_domain::item::{
    AssetRef, ERROR_ITEM_KIND, ItemError, ItemState, OutputItem, Provenance, fallback_preview,
    sanitize_error_reason, sanitize_fallback_text, valid_kind, valid_media_type, validate_content,
};
use console_domain::kernel::{
    FailureReason, KernelExit, KernelLevel, LaunchSpec, LostReason, TerminalSize,
};
use console_domain::limits::{
    MAX_ASSET_BYTES, MAX_ASSET_PART_BYTES, MAX_ITEM_ASSETS, MAX_ITEM_ERROR_BYTES, has_control_chars,
};
use console_domain::output::{LogicalLine, OutputSource};
use console_domain::run::RunStatus;
use console_domain::time::Timestamp;

use bytes::{BufMut as _, Bytes, BytesMut};
use prost::Message as _;

use crate::common::MAX_FRAME_LEN;
use crate::common::convert::{
    ConvertError, WireId, clipboard_verdict_from_wire, clipboard_verdict_to_wire,
    completion_items_to_wire, failure_from_wire, failure_to_wire, id, item_state_from_wire,
    item_state_to_wire, kernel_completion_from_wire, kernel_completion_to_wire,
    kernel_level_from_wire, kernel_level_to_wire, lost_from_wire, lost_to_wire, needs_c2_2_keys,
    optional_id, optional_id_bytes, optional_path, reported_path, run_status_from_wire,
    run_status_to_wire,
};
use crate::common::error::{ErrorCode, RemoteError};
use crate::common::handshake::ClientKind;
use crate::frame::{FrameError, HEADER_LEN};
use crate::version::ProtocolVersion;

/// Generated types of package `console.host.v1`.
pub use crate::wire::console::host::v1 as pb;

use pb::daemon_message::Body as DaemonBody;
use pb::host_message::Body as HostBody;

/// Host protocol 1.0 (contract C-2.0).
pub const V1_0: ProtocolVersion = ProtocolVersion::new(1, 0);

/// Host protocol 1.1 (contract C-2.1): `complete` and `completions`, the discarded type-ahead
/// in `run_started`, and the fallback to Raw level (a fallback run in `launch`,
/// `kernel_hello` RAW).
pub const V1_1: ProtocolVersion = ProtocolVersion::new(1, 1);

/// Host protocol 1.2 (contract C-2.2): the modifier and media keys, and a key's shifted
/// character and Windows virtual key, in `input`; OSC 52 clipboard writes (`clipboard_write`,
/// `clipboard_decision`).
pub const V1_2: ProtocolVersion = ProtocolVersion::new(1, 2);

/// Host protocol 1.3 (contract C-2.3): CROP items and assets (`crop_item`, `crop_asset_part`),
/// path and link questions (`translate_path`, `resolve_link` and their answers), and a WSL2
/// kernel's user and shell in `kernel_hello`.
pub const V1_3: ProtocolVersion = ProtocolVersion::new(1, 3);

/// The newest host protocol version of the contract (C-2.3).
pub const CURRENT: ProtocolVersion = V1_3;

/// Versions a daemon of this build serves: 1.0 to 1.3 hosts, by negotiation. A daemon supports
/// the current and the previous host protocol major, so that it reconnects to the hosts of the
/// release before (spec §6.8); 1 is the first major, so there is no previous one yet. A daemon
/// of 1.3 stores what `crop_item` and `crop_asset_part` carry (host.md "Versions").
pub const DAEMON_SUPPORTED: &[ProtocolVersion] = &[V1_3];

/// Versions a session host of this build speaks: up to 1.3. A host of 1.3 relays CROP items and
/// assets and answers `translate_path` and `resolve_link` (a session that is no WSL2 session
/// answers UNAVAILABLE at once, host.md "Paths and links (1.3)").
pub const HOST_SUPPORTED: &[ProtocolVersion] = &[V1_3];

/// The client kinds a session host's endpoint conversation accepts: the host itself.
pub const ACCEPTED_KINDS: &[ClientKind] = &[ClientKind::Host];

/// Most bytes of unacknowledged output a session host keeps; beyond it the host stops reading
/// the pseudoterminal: 8 MB *(tunable)* (spec §10.3).
pub const HOST_UNACKED_BUDGET: u64 = 8 * 1024 * 1024;

/// Most bytes of a kernel session's output the daemon holds before flushing them: 1 MB
/// *(tunable)* (spec §10.3). The window the daemon opens for its host's `output` and `screen`.
pub const DAEMON_UNFLUSHED_BUDGET: u64 = 1024 * 1024;

/// Most bytes of input a session host holds before writing them to the pseudoterminal: 1 MiB
/// *(tunable)*. The window the host opens for the daemon's `input`.
pub const HOST_INPUT_WINDOW: u64 = MAX_FRAME_LEN as u64;

/// The smallest window: the frame limit, so a sender that gets its whole window back can always
/// send its next message (spec §6.5: credit never deadlocks a connection).
pub const MIN_WINDOW: u64 = MAX_FRAME_LEN as u64;

// Both windows fit any frame.
const _: () = assert!(DAEMON_UNFLUSHED_BUDGET >= MIN_WINDOW && HOST_INPUT_WINDOW >= MIN_WINDOW);

/// Whether a connection that negotiated `negotiated` carries `complete` and `completions`
/// (host 1.1): the daemon never sends `complete` to a 1.0 host.
#[must_use]
pub fn supports_completion(negotiated: ProtocolVersion) -> bool {
    negotiated >= V1_1
}

/// Whether a connection that negotiated `negotiated` carries the fallback to Raw level (host
/// 1.1): a fallback run in `launch` and `kernel_hello` RAW. A 1.0 host's launch rule refuses a
/// `raw_run` on a Full or Prompt launch, and a 1.0 daemon refuses `kernel_hello` RAW.
#[must_use]
pub fn supports_fallback(negotiated: ProtocolVersion) -> bool {
    negotiated >= V1_1
}

/// Whether a connection that negotiated `negotiated` carries `event` in an `input`: every event
/// from 1.2, and before it every event but a key event of a named key that is not of C-2.0
/// (the modifier and media keys of 1.2, and keys of later minors), which a host below 1.2
/// cannot decode ([`crate::common::convert::needs_c2_2_keys`]). The daemon sends nothing for
/// such an event to such a host and answers its client `UNSUPPORTED`. The fields 1.2 added to
/// a key event need no check: a host below 1.2 ignores them.
#[must_use]
pub fn supports_input(negotiated: ProtocolVersion, event: &InputEvent) -> bool {
    negotiated >= V1_2 || !needs_c2_2_keys(event)
}

/// Whether a connection that negotiated `negotiated` carries OSC 52 clipboard writes (host
/// 1.2): the host sends `clipboard_write` and the daemon `clipboard_decision` only there. A
/// daemon below 1.2 would end the connection for a `clipboard_write`.
#[must_use]
pub fn supports_clipboard(negotiated: ProtocolVersion) -> bool {
    negotiated >= V1_2
}

/// Whether a connection that negotiated `negotiated` carries CROP items and assets (host 1.3):
/// the host sends `crop_item` and `crop_asset_part` only there. Below 1.3 nothing a producer
/// submits enters the reliable sequence (which a daemon below 1.3 could not read, and which
/// must never wait behind a message it cannot send): while its connection, or with none its
/// last one, is below 1.3, the host's CROP endpoint answers the producer "unavailable". A host
/// that holds an unacknowledged CROP message accepts only a `hello_ack` of 1.3 or later, as one
/// that has fallen back to Raw level accepts only 1.1 (host.md "Versions").
#[must_use]
pub fn supports_crop(negotiated: ProtocolVersion) -> bool {
    negotiated >= V1_3
}

/// Whether a connection that negotiated `negotiated` carries path and link questions (host
/// 1.3): the daemon asks `translate_path` and `resolve_link` only there.
#[must_use]
pub fn supports_paths(negotiated: ProtocolVersion) -> bool {
    negotiated >= V1_3
}

/// Most path and link questions the daemon has outstanding on one host connection *(tunable)*:
/// a client's `translate_path` or `resolve_link` beyond them is answered `BUSY`, so no client
/// can make a distribution run `wslpath` without bound (spec §10.3).
pub const MAX_PATH_QUESTIONS: usize = 16;

// A host connection can always take a question.
const _: () = assert!(MAX_PATH_QUESTIONS > 0);

/// The `clipboard_decision` that tells a host of 1.2 the daemon's verdict: on every connection
/// of 1.2, when the verdict changes, and after a write dropped for want of a client to ask
/// ([`ClipboardVerdict::Undecided`]).
#[must_use]
pub fn clipboard_decision(verdict: ClipboardVerdict) -> pb::ClipboardDecision {
    pb::ClipboardDecision { verdict: clipboard_verdict_to_wire(verdict) }
}

/// The verdict a `clipboard_decision` carries: an unknown or unspecified one reads as
/// [`ClipboardVerdict::Undecided`], never as an allow.
#[must_use]
pub fn clipboard_verdict(decision: &pb::ClipboardDecision) -> ClipboardVerdict {
    clipboard_verdict_from_wire(decision.verdict)
}

/// The `launch` a daemon sends on a connection that negotiated `negotiated`. `raw_run` is the
/// run of the kernel at Raw level: a Raw launch's one run, which it always names; or a Full or
/// Prompt launch's fallback run, which it names only where [`supports_fallback`] (without one the
/// kernel never falls back to Raw).
///
/// # Errors
///
/// [`ConvertError::Missing`] for a Raw launch without its run.
pub fn launch_command(
    launch: LaunchSpec,
    size: TerminalSize,
    raw_run: Option<RunId>,
    negotiated: ProtocolVersion,
) -> Result<HostCommand, ConvertError> {
    let raw_run = match launch.level {
        KernelLevel::Raw => Some(raw_run.ok_or(ConvertError::Missing("raw_run"))?),
        KernelLevel::Full | KernelLevel::Prompt => {
            raw_run.filter(|_| supports_fallback(negotiated))
        }
    };
    Ok(HostCommand::Launch { launch, size, raw_run })
}

/// True for the host messages that carry a reliable sequence number: the run events and output
/// ([`HostEvent`]) and (1.3) the CROP messages ([`CropMessage`]).
#[must_use]
pub fn is_reliable(body: &HostBody) -> bool {
    matches!(
        body,
        HostBody::KernelHello(_)
            | HostBody::RunStarted(_)
            | HostBody::RunFinished(_)
            | HostBody::Output(_)
            | HostBody::KernelExited(_)
            | HostBody::KernelLost(_)
            | HostBody::SpawnFailed(_)
            | HostBody::CropItem(_)
            | HostBody::CropAssetPart(_)
    )
}

/// True for the host messages that end the session (spec §6.6 final states): `kernel_exited`,
/// (1.3) `kernel_lost`, and `spawn_failed`. Each is the host's last reliable message.
#[must_use]
pub fn ends_session(body: &HostBody) -> bool {
    matches!(body, HostBody::KernelExited(_) | HostBody::KernelLost(_) | HostBody::SpawnFailed(_))
}

/// True when a host message counts against the credit the daemon granted: only data, `output`,
/// `screen`, (1.2) `clipboard_write`, and (1.3) `crop_item` and `crop_asset_part`. Control never
/// waits for credit (spec §6.5).
#[must_use]
pub fn host_message_uses_credit(body: &HostBody) -> bool {
    matches!(
        body,
        HostBody::Output(_)
            | HostBody::Screen(_)
            | HostBody::ClipboardWrite(_)
            | HostBody::CropItem(_)
            | HostBody::CropAssetPart(_)
    )
}

/// Field numbers of `HostMessage` and `OutputLines` (`host.proto`) that [`output_frame`] writes
/// itself. The tests check its frames against the codec's, byte for byte.
const HOST_MESSAGE_SEQ: u32 = 1;
const HOST_MESSAGE_OUTPUT: u32 = 33;
const OUTPUT_STREAM: u32 = 1;
const OUTPUT_FIRST_LINE: u32 = 2;
const OUTPUT_LINES: u32 = 3;
const OUTPUT_AT_MS: u32 = 4;

/// Appends `line` to `lines`, the encoded lines of an `output` message ([`output_frame`]), as
/// one element of its `lines` field.
pub fn push_output_line(line: &crate::common::pb::Line, lines: &mut BytesMut) {
    prost::encoding::message::encode(OUTPUT_LINES, line, lines);
}

/// The frame of the reliable `output` message `seq` (a `HostMessage` whose body is
/// `OutputLines` with `stream`, `first_line`, the lines encoded in `lines` by
/// [`push_output_line`], and `at_ms`), with its payload length (what credit and the budget
/// count): byte for byte the frame `common::codec` makes of that message, but each line is
/// encoded once, as it was added, instead of being measured and encoded again with the whole
/// message (every byte of output passes here, spec §1.5 M-08). A message beyond the frame limit
/// is refused, as the codec refuses it.
pub fn output_frame(
    seq: u64,
    stream: &pb::OutputStream,
    first_line: u64,
    lines: &[u8],
    at_ms: u64,
) -> Result<(Bytes, u64), FrameError> {
    use prost::encoding::{WireType, encode_key, encode_varint, encoded_len_varint, key_len};
    // A field of a varint, which proto3 leaves out when it is zero.
    let varint_len = |tag: u32, value: u64| {
        if value == 0 { 0 } else { key_len(tag) + encoded_len_varint(value) }
    };
    let put_varint = |tag: u32, value: u64, frame: &mut BytesMut| {
        if value != 0 {
            encode_key(tag, WireType::Varint, frame);
            encode_varint(value, frame);
        }
    };
    let stream_len = stream.encoded_len();
    let body = key_len(OUTPUT_STREAM)
        + encoded_len_varint(stream_len as u64)
        + stream_len
        + varint_len(OUTPUT_FIRST_LINE, first_line)
        + lines.len()
        + varint_len(OUTPUT_AT_MS, at_ms);
    let payload = varint_len(HOST_MESSAGE_SEQ, seq)
        + key_len(HOST_MESSAGE_OUTPUT)
        + encoded_len_varint(body as u64)
        + body;
    if payload > MAX_FRAME_LEN {
        return Err(FrameError::TooLarge { len: payload, max: MAX_FRAME_LEN });
    }
    let mut frame = BytesMut::with_capacity(HEADER_LEN + payload);
    // At most `MAX_FRAME_LEN`, so the cast is lossless.
    frame.put_u32(payload as u32);
    put_varint(HOST_MESSAGE_SEQ, seq, &mut frame);
    encode_key(HOST_MESSAGE_OUTPUT, WireType::LengthDelimited, &mut frame);
    encode_varint(body as u64, &mut frame);
    prost::encoding::message::encode(OUTPUT_STREAM, stream, &mut frame);
    put_varint(OUTPUT_FIRST_LINE, first_line, &mut frame);
    frame.extend_from_slice(lines);
    put_varint(OUTPUT_AT_MS, at_ms, &mut frame);
    Ok((frame.freeze(), payload as u64))
}

/// True when a daemon message counts against the credit the host granted: only `input`.
/// `launch`, `submit_run`, `resize`, `interrupt`, `terminate`, `kill`, `watch_screen`,
/// `complete`, `credit`, and `ack` never wait for credit, so an interrupt reaches a program that
/// reads no input.
#[must_use]
pub fn daemon_message_uses_credit(body: &DaemonBody) -> bool {
    matches!(body, DaemonBody::Input(_))
}

/// Checks a host message: it has a body, and a reliable message carries a non-zero sequence
/// number while every other carries 0.
pub fn check_host_message(message: &pb::HostMessage) -> Result<(), RemoteError> {
    let Some(body) = &message.body else {
        return Err(RemoteError::new(ErrorCode::Unsupported, "host message without a body"));
    };
    if is_reliable(body) == (message.seq == 0) {
        return Err(RemoteError::new(
            ErrorCode::Unsupported,
            "sequence number does not match the message",
        ));
    }
    Ok(())
}

/// What a receiver does with a reliable message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// The next message: apply it.
    New,
    /// Already received (resent after a reconnect): ignore it.
    Duplicate,
}

/// A reliable message arrived out of order: a protocol error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("expected reliable message {expected}, got {got}")]
pub struct SequenceGap {
    /// The next sequence number.
    pub expected: u64,
    /// The one received.
    pub got: u64,
}

/// The daemon's side of the reliable sequence of one session host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReliableReceiver {
    last: u64,
}

impl ReliableReceiver {
    /// A receiver that has everything up to `stored` (0: nothing), as the daemon's store says.
    /// The daemon sends `Ack { through_seq: stored }` so the host resends from `stored + 1`.
    #[must_use]
    pub const fn new(stored: u64) -> Self {
        Self { last: stored }
    }

    /// The last sequence number received.
    #[must_use]
    pub const fn last(&self) -> u64 {
        self.last
    }

    /// Classifies a reliable message by its sequence number.
    pub fn receive(&mut self, seq: u64) -> Result<Delivery, SequenceGap> {
        if seq == 0 || seq > self.last + 1 {
            return Err(SequenceGap { expected: self.last + 1, got: seq });
        }
        if seq <= self.last {
            return Ok(Delivery::Duplicate);
        }
        self.last = seq;
        Ok(Delivery::New)
    }
}

/// A violation of the credit window: a protocol error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CreditError {
    /// The window opened is smaller than [`MIN_WINDOW`].
    #[error("credit window of {0} bytes is below the frame limit")]
    SmallWindow(u64),
    /// A returned grant would raise the sender's credit above the window.
    #[error("credit grant of {grant} bytes exceeds the window of {window} bytes")]
    Overflow {
        /// The window.
        window: u64,
        /// The grant.
        grant: u64,
    },
    /// The sender sent more data than the window allows.
    #[error("{len} bytes of data with {held} of {window} bytes held")]
    Overrun {
        /// The window.
        window: u64,
        /// Bytes the receiver holds unconsumed.
        held: u64,
        /// The length of the message received.
        len: u64,
    },
}

/// The sender's credit on one connection (spec §6.3, §6.5): the first grant opens the window,
/// later grants return consumed bytes. A data message is sent only while its length fits; the
/// sender's credit never exceeds the window. Every connection starts from [`Credit::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Credit {
    window: u64,
    available: u64,
}

impl Credit {
    /// No window yet.
    #[must_use]
    pub const fn new() -> Self {
        Self { window: 0, available: 0 }
    }

    /// The window; 0 until the receiver opened it.
    #[must_use]
    pub const fn window(&self) -> u64 {
        self.window
    }

    /// Bytes that may be sent now.
    #[must_use]
    pub const fn available(&self) -> u64 {
        self.available
    }

    /// Applies a `credit` message: the first opens the window (at least [`MIN_WINDOW`]), later
    /// ones return bytes, never beyond the window.
    pub fn receive(&mut self, grant: u64) -> Result<(), CreditError> {
        if self.window == 0 {
            if grant < MIN_WINDOW {
                return Err(CreditError::SmallWindow(grant));
            }
            self.window = grant;
            self.available = grant;
            return Ok(());
        }
        match self.available.checked_add(grant).filter(|total| *total <= self.window) {
            Some(total) => {
                self.available = total;
                Ok(())
            }
            None => Err(CreditError::Overflow { window: self.window, grant }),
        }
    }

    /// Spends `len` bytes if they fit; returns whether the data message may be sent.
    pub fn try_spend(&mut self, len: u64) -> bool {
        match self.available.checked_sub(len) {
            Some(left) => {
                self.available = left;
                true
            }
            None => false,
        }
    }
}

/// The receiver's side of a credit window on one connection: what it holds unconsumed, and the
/// bytes to return as it consumes them (spec §6.5, §10.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    window: u64,
    held: u64,
}

impl Window {
    /// Opens a window of `window` bytes (at least [`MIN_WINDOW`]); send the returned grant as
    /// the connection's first `credit`. Open it only once nothing from an earlier connection is
    /// held any more.
    pub fn open(window: u64) -> Result<(Self, u64), CreditError> {
        if window < MIN_WINDOW {
            return Err(CreditError::SmallWindow(window));
        }
        Ok((Self { window, held: 0 }, window))
    }

    /// Bytes received and not yet consumed; never more than the window.
    #[must_use]
    pub const fn held(&self) -> u64 {
        self.held
    }

    /// A data message of `len` bytes arrived. More than the window allows is a protocol error.
    pub fn received(&mut self, len: u64) -> Result<(), CreditError> {
        match self.held.checked_add(len).filter(|total| *total <= self.window) {
            Some(total) => {
                self.held = total;
                Ok(())
            }
            None => Err(CreditError::Overrun { window: self.window, held: self.held, len }),
        }
    }

    /// `len` bytes were consumed (written to the store's chunk files, written to the
    /// pseudoterminal). Returns the grant to send back promptly: exactly the bytes consumed.
    pub fn consumed(&mut self, len: u64) -> u64 {
        let len = len.min(self.held);
        self.held -= len;
        len
    }
}

/// When a receiver has consumed a data message and returns its length as credit (spec §6.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Consumption {
    /// At once, on receipt: a `screen` update applied to the relay's screen state, an `output`
    /// or (1.3) CROP message the daemon already has (resent after a reconnect), a
    /// `clipboard_write` (passed on or dropped, never stored), an `input` the host drops.
    Now,
    /// Once the daemon has written the lines of an `output`, or (1.3) a `crop_item` or
    /// `crop_asset_part`, to its files (not necessarily durable, ADR-114; only `ack` says that,
    /// spec §10.2).
    WhenFlushed,
    /// Once the host has written an `input` to the pseudoterminal.
    WhenWritten,
}

/// Daemon side: when the credit of a host message returns; `None` for control messages, which
/// use no credit. `delivery` is how [`ReliableReceiver::receive`] classified a reliable one.
#[must_use]
pub fn host_data_consumption(body: &HostBody, delivery: Option<Delivery>) -> Option<Consumption> {
    match body {
        HostBody::Output(_) | HostBody::CropItem(_) | HostBody::CropAssetPart(_)
            if delivery == Some(Delivery::Duplicate) =>
        {
            Some(Consumption::Now)
        }
        HostBody::Output(_) | HostBody::CropItem(_) | HostBody::CropAssetPart(_) => {
            Some(Consumption::WhenFlushed)
        }
        HostBody::Screen(_) | HostBody::ClipboardWrite(_) => Some(Consumption::Now),
        _ => None,
    }
}

/// Host side: what becomes of an `input` for `run` with sequence number `seq`, and when its
/// credit returns. It is written (credit when written) only if `run` is the run in progress and
/// `seq` is above the last applied; otherwise it is dropped and its credit returns at once.
pub fn input_consumption(
    order: &mut InputSequence,
    handed: &HandedRun,
    run: RunId,
    seq: u64,
) -> Consumption {
    if handed.in_progress() == Some(run) && order.accept(seq) {
        Consumption::WhenWritten
    } else {
        Consumption::Now
    }
}

/// The session host's record of the live screen the daemon watches on this connection. After a
/// (re)connection nothing is watched: the host sends no `screen` until `watch_screen`
/// (spec §6.8, §7.4 kind 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ScreenWatch {
    run: Option<RunId>,
}

impl ScreenWatch {
    /// A new connection: nothing watched.
    #[must_use]
    pub const fn new() -> Self {
        Self { run: None }
    }

    /// Applies a `watch_screen`.
    pub fn watch(&mut self, run: RunId, watch: bool) {
        if watch {
            self.run = Some(run);
        } else if self.run == Some(run) {
            self.run = None;
        }
    }

    /// Whether the host may send `screen` updates for `run`.
    #[must_use]
    pub fn may_send(&self, run: RunId) -> bool {
        self.run == Some(run)
    }
}

/// The session host's OSC 52 writes of its kernel session (host 1.2; host.md "Clipboard
/// (1.2)"; spec §12.2). The daemon is the one authority: the host keeps no verdict across
/// connections. Until it hears the daemon's verdict on a connection (`clipboard_decision`,
/// which the daemon sends on every connection of 1.2) it holds at most one write, a newer one
/// replacing it. On [`ClipboardVerdict::Undecided`] it reports one write, the question, and
/// holds at most one more until the next verdict; on [`ClipboardVerdict::Allow`] it reports
/// the one held and every later write; on [`ClipboardVerdict::Deny`] none. The host reports a
/// write only where this returns it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClipboardGate {
    verdict: Option<ClipboardVerdict>,
    asking: bool,
    held: Option<ClipboardWrite>,
}

impl ClipboardGate {
    /// No verdict heard, nothing held.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The verdict heard on this connection, if any.
    #[must_use]
    pub fn verdict(&self) -> Option<ClipboardVerdict> {
        self.verdict
    }

    /// The write held, if any.
    #[must_use]
    pub fn held(&self) -> Option<&ClipboardWrite> {
        self.held.as_ref()
    }

    /// A program asked to write: the write to report now, if any; otherwise it is held (until
    /// the next verdict) or dropped (after a deny).
    pub fn write(&mut self, write: ClipboardWrite) -> Option<ClipboardWrite> {
        match self.verdict {
            Some(ClipboardVerdict::Allow) => Some(write),
            Some(ClipboardVerdict::Deny) => None,
            Some(ClipboardVerdict::Undecided) if !self.asking => {
                self.asking = true;
                Some(write)
            }
            _ => {
                self.held = Some(write);
                None
            }
        }
    }

    /// The daemon's `clipboard_decision`: the write held, to report now after an allow, or as
    /// the next question after an undecided.
    pub fn heard(&mut self, verdict: ClipboardVerdict) -> Option<ClipboardWrite> {
        self.verdict = Some(verdict);
        self.asking = false;
        match verdict {
            ClipboardVerdict::Allow => self.held.take(),
            ClipboardVerdict::Deny => {
                self.held = None;
                None
            }
            ClipboardVerdict::Undecided => {
                let held = self.held.take();
                self.asking = held.is_some();
                held
            }
        }
    }

    /// A new daemon connection (of 1.2 or not), or none: the host forgets the verdict and holds
    /// writes until it hears one.
    pub fn connection_changed(&mut self) {
        self.verdict = None;
        self.asking = false;
    }
}

/// What a (re)connecting daemon learns from its session host (spec §6.8, §10.4): sent once,
/// right after the handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostStatus {
    /// The kernel session the host serves.
    pub kernel_session: KernelSessionId,
    /// The kernel was launched; a host that was not waits for `launch`.
    pub launched: bool,
    /// The sequence number the host's next new reliable message will carry (at least 1).
    pub next_seq: u64,
    /// The terminal size in effect.
    pub size: TerminalSize,
    /// The run handed to the kernel and not yet finished, started or not.
    pub run: Option<RunId>,
    /// The last input sequence number applied (0: none).
    pub last_input_seq: u64,
}

impl From<&HostStatus> for pb::HostStatus {
    fn from(status: &HostStatus) -> Self {
        pb::HostStatus {
            kernel_session: status.kernel_session.to_wire(),
            launched: status.launched,
            next_seq: status.next_seq,
            size: Some(status.size.into()),
            run: optional_id_bytes(status.run),
            last_input_seq: status.last_input_seq,
        }
    }
}

impl TryFrom<pb::HostStatus> for HostStatus {
    type Error = ConvertError;

    fn try_from(status: pb::HostStatus) -> Result<Self, ConvertError> {
        let run = optional_id("run", &status.run)?;
        if status.next_seq == 0 {
            return Err(ConvertError::OutOfRange("next_seq"));
        }
        if run.is_some() && !status.launched {
            return Err(ConvertError::Invalid {
                field: "run",
                reason: "a run before launch".into(),
            });
        }
        Ok(HostStatus {
            kernel_session: id("kernel_session", &status.kernel_session)?,
            launched: status.launched,
            next_seq: status.next_seq,
            size: status.size.ok_or(ConvertError::Missing("size"))?.try_into()?,
            run,
            last_input_seq: status.last_input_seq,
        })
    }
}

/// What the session host does with a `submit_run`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Submission {
    /// Hand the run to the kernel.
    Execute,
    /// The run was handed over already (a daemon repeating it after a reconnect): ignore it,
    /// never execute it twice (spec §3.6 "No hidden replay").
    AlreadyHandedOver,
}

/// A `submit_run` for another run while one is in progress: a protocol error (spec §3.6: one
/// run at a time).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("run {submitted} submitted while run {current} is in progress")]
pub struct RunInProgress {
    /// The run in progress.
    pub current: RunId,
    /// The run submitted.
    pub submitted: RunId,
}

/// The session host's record of the run it handed to the kernel, which makes `submit_run`
/// idempotent across daemon reconnects. The host keeps it for its whole lifetime; a Raw-level
/// kernel's run counts as handed over at `launch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HandedRun {
    last: Option<RunId>,
    in_progress: bool,
}

impl HandedRun {
    /// Nothing handed over yet.
    #[must_use]
    pub const fn new() -> Self {
        Self { last: None, in_progress: false }
    }

    /// The run in progress, for [`HostStatus::run`].
    #[must_use]
    pub fn in_progress(&self) -> Option<RunId> {
        self.last.filter(|_| self.in_progress)
    }

    /// Decides on a `submit_run`: execute it, ignore a repetition of the run handed over last,
    /// or refuse another run while one is in progress.
    pub fn submit(&mut self, run: RunId) -> Result<Submission, RunInProgress> {
        if self.last == Some(run) {
            return Ok(Submission::AlreadyHandedOver);
        }
        if let Some(current) = self.in_progress() {
            return Err(RunInProgress { current, submitted: run });
        }
        self.last = Some(run);
        self.in_progress = true;
        Ok(Submission::Execute)
    }

    /// The run ended (its `run_finished` was sent).
    pub fn finished(&mut self, run: RunId) {
        if self.last == Some(run) {
            self.in_progress = false;
        }
    }
}

/// The input order of one kernel session (spec §4.6: one monotonic sequence number), which
/// continues across daemon connections from [`HostStatus::last_input_seq`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct InputSequence {
    last: u64,
}

impl InputSequence {
    /// The order after `last_input_seq` (0: nothing applied yet).
    #[must_use]
    pub const fn continuing_after(last_input_seq: u64) -> Self {
        Self { last: last_input_seq }
    }

    /// The last sequence number assigned or applied.
    #[must_use]
    pub const fn last(&self) -> u64 {
        self.last
    }

    /// Daemon side: assigns the number of the next input event.
    pub fn assign(&mut self) -> u64 {
        self.last += 1;
        self.last
    }

    /// Host side: whether to apply an event with this number. Only a number greater than the
    /// last applied is applied, so no event is typed twice.
    pub fn accept(&mut self, seq: u64) -> bool {
        if seq <= self.last {
            return false;
        }
        self.last = seq;
        true
    }
}

/// The output stream lines belong to (spec §4.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OutputStream {
    /// The output of a run.
    Run(RunId),
    /// The kernel's startup output (spec §4.4 item 7).
    Startup,
    /// A burst of background output, numbered from 1 (spec §4.5 rule 2).
    Background(u64),
}

/// A reliable message from the session host: everything the daemon records about the kernel
/// session (spec §6.2 "run events, output lines"; §6.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostEvent {
    /// The kernel is ready at `level`: Full or Prompt, or (host 1.1) Raw when integration did
    /// not come up (spec §4.2 fallback): the kernel is then its fallback run, the `raw_run` of
    /// its [`HostCommand::Launch`], which the host started itself and reports next with
    /// [`HostEvent::RunStarted`]. A Raw launch sends none, and neither does a launch without
    /// `raw_run`.
    KernelHello {
        /// The level achieved (spec §4.2).
        level: KernelLevel,
        /// The kernel's working directory.
        cwd: Option<EnvPath>,
        /// For a kernel inside a WSL2 distribution (host 1.3): who it runs as through its
        /// agent, or its fallback mode and why (spec §6.10); `None` for a host kernel and from
        /// a host below 1.3.
        wsl: Option<WslKernel>,
    },
    /// A run's start marker arrived.
    RunStarted {
        /// The run.
        run: RunId,
        /// When.
        at: Timestamp,
        /// The working directory at the start.
        cwd: Option<EnvPath>,
        /// Bytes of type-ahead the kernel discarded right before the run (spec §4.4 item 4);
        /// a 1.0 host reports 0.
        type_ahead_discarded: u64,
    },
    /// A run ended.
    RunFinished {
        /// The run.
        run: RunId,
        /// When.
        at: Timestamp,
        /// A final status.
        status: RunStatus,
        /// The working directory at the end.
        cwd: Option<EnvPath>,
        /// The run used the alternate screen.
        interactive: bool,
    },
    /// Lines appended to a stream.
    Output {
        /// The stream.
        stream: OutputStream,
        /// Index of the first line.
        first_line: u64,
        /// The lines.
        lines: Vec<LogicalLine>,
        /// When they were produced.
        at: Timestamp,
    },
    /// The kernel process ended.
    KernelExited {
        /// How.
        exit: KernelExit,
        /// When.
        at: Timestamp,
    },
    /// The kernel was lost (host 1.3; spec §6.6 `Lost`): its pseudoterminal ended with no exit
    /// to report, for example a WSL2 kernel's agent when the VM stopped (spec §6.8).
    KernelLost {
        /// Why.
        reason: LostReason,
        /// When.
        at: Timestamp,
    },
    /// The kernel could not start.
    SpawnFailed(FailureReason),
}

impl HostEvent {
    /// Whether this event ends the session (spec §6.6 final states); it is then the host's
    /// last reliable message.
    #[must_use]
    pub fn ends_session(&self) -> bool {
        matches!(
            self,
            HostEvent::KernelExited { .. }
                | HostEvent::KernelLost { .. }
                | HostEvent::SpawnFailed(_)
        )
    }
}

/// A command from the daemon to its session host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostCommand {
    /// Start the kernel; `raw_run` names the run of the kernel at Raw level.
    Launch {
        /// What to start.
        launch: LaunchSpec,
        /// Its terminal size.
        size: TerminalSize,
        /// For a Raw launch its one run (required). For a Full or Prompt launch (host 1.1,
        /// optional) its fallback run: the run the kernel becomes if its integration does not
        /// come up; without one, it never falls back to Raw.
        raw_run: Option<RunId>,
    },
    /// Hand the next run to the kernel.
    SubmitRun {
        /// The run.
        run: RunId,
        /// Exactly the text to execute.
        text: String,
    },
    /// An input event for the running run, with its place in the input order.
    Input {
        /// The run the event is meant for.
        run: RunId,
        /// Its sequence number (spec §4.6).
        seq: u64,
        /// The event.
        event: InputEvent,
    },
    /// The terminal size in effect.
    Resize(TerminalSize),
    /// Interrupt the run's foreground program.
    Interrupt(RunId),
    /// End the kernel gracefully.
    Terminate,
    /// End the kernel forcibly.
    Kill,
    /// Start or stop sending the run's live screen.
    WatchScreen {
        /// The run.
        run: RunId,
        /// Start (`true`) or stop.
        watch: bool,
    },
}

/// Encodes a reliable event as the session host sends it. A working directory comes from the
/// shell (a POSIX directory name may hold a newline): one that fails validation is dropped and
/// becomes unknown, so the daemon never refuses a reliable message because of what a program
/// did. Lines are valid by construction ([`LogicalLine`]).
impl From<&HostEvent> for HostBody {
    fn from(event: &HostEvent) -> Self {
        match event {
            HostEvent::KernelHello { level, cwd, wsl } => {
                // What the distribution reported is untrusted: an invalid identity is dropped,
                // so the daemon never refuses the reliable hello because of it.
                let (identity, fallback) = wsl_kernel_to_wire(wsl.as_ref());
                HostBody::KernelHello(pb::KernelHello {
                    level: kernel_level_to_wire(*level),
                    cwd: reported_path(cwd.as_ref()),
                    wsl: identity,
                    fallback,
                })
            }
            HostEvent::RunStarted { run, at, cwd, type_ahead_discarded } => {
                HostBody::RunStarted(pb::RunStarted {
                    run: run.to_wire(),
                    at_ms: at.0,
                    cwd: reported_path(cwd.as_ref()),
                    type_ahead_discarded: *type_ahead_discarded,
                })
            }
            HostEvent::RunFinished { run, at, status, cwd, interactive } => {
                let (status, exit_code) = run_status_to_wire(*status);
                HostBody::RunFinished(pb::RunFinished {
                    run: run.to_wire(),
                    at_ms: at.0,
                    status,
                    exit_code,
                    cwd: reported_path(cwd.as_ref()),
                    interactive: *interactive,
                })
            }
            HostEvent::Output { stream, first_line, lines, at } => {
                use pb::output_stream::Stream;
                let stream = match stream {
                    OutputStream::Run(run) => Stream::Run(run.to_wire()),
                    OutputStream::Startup => Stream::Startup(true),
                    OutputStream::Background(burst) => Stream::BackgroundBurst(*burst),
                };
                HostBody::Output(pb::OutputLines {
                    stream: Some(pb::OutputStream { stream: Some(stream) }),
                    first_line: *first_line,
                    lines: lines.iter().map(Into::into).collect(),
                    at_ms: at.0,
                })
            }
            HostEvent::KernelExited { exit, at } => {
                HostBody::KernelExited(pb::KernelExited { exit: Some((*exit).into()), at_ms: at.0 })
            }
            HostEvent::KernelLost { reason, at } => {
                HostBody::KernelLost(pb::KernelLost { reason: lost_to_wire(*reason), at_ms: at.0 })
            }
            HostEvent::SpawnFailed(reason) => {
                HostBody::SpawnFailed(pb::SpawnFailed { reason: failure_to_wire(*reason) })
            }
        }
    }
}

impl TryFrom<HostBody> for HostEvent {
    type Error = ConvertError;

    fn try_from(body: HostBody) -> Result<Self, ConvertError> {
        let event = match body {
            HostBody::KernelHello(hello) => HostEvent::KernelHello {
                level: kernel_level_from_wire(hello.level)?,
                cwd: optional_path(hello.cwd)?,
                // Presentation only, and untrusted: an identity this daemon finds invalid (a
                // host of another build, other limits) reads as absent, so the reliable hello is
                // never refused for it.
                wsl: wsl_kernel_from_wire(hello.wsl, hello.fallback)?,
            },
            HostBody::RunStarted(s) => HostEvent::RunStarted {
                run: id("run", &s.run)?,
                at: Timestamp(s.at_ms),
                cwd: optional_path(s.cwd)?,
                type_ahead_discarded: s.type_ahead_discarded,
            },
            HostBody::RunFinished(f) => {
                let status = run_status_from_wire(f.status, f.exit_code)?;
                if !status.is_finished() {
                    return Err(ConvertError::Invalid {
                        field: "status",
                        reason: "not a final status".into(),
                    });
                }
                HostEvent::RunFinished {
                    run: id("run", &f.run)?,
                    at: Timestamp(f.at_ms),
                    status,
                    cwd: optional_path(f.cwd)?,
                    interactive: f.interactive,
                }
            }
            HostBody::Output(o) => {
                use pb::output_stream::Stream;
                let stream =
                    match o.stream.and_then(|s| s.stream).ok_or(ConvertError::Missing("stream"))? {
                        Stream::Run(run) => OutputStream::Run(id("stream.run", &run)?),
                        Stream::Startup(true) => OutputStream::Startup,
                        Stream::BackgroundBurst(burst) if burst > 0 => {
                            OutputStream::Background(burst)
                        }
                        Stream::Startup(false) | Stream::BackgroundBurst(_) => {
                            return Err(ConvertError::OutOfRange("stream"));
                        }
                    };
                HostEvent::Output {
                    stream,
                    first_line: o.first_line,
                    lines: o.lines.into_iter().map(TryInto::try_into).collect::<Result<_, _>>()?,
                    at: Timestamp(o.at_ms),
                }
            }
            HostBody::KernelExited(e) => HostEvent::KernelExited {
                exit: e.exit.ok_or(ConvertError::Missing("exit"))?.try_into()?,
                at: Timestamp(e.at_ms),
            },
            HostBody::KernelLost(lost) => HostEvent::KernelLost {
                reason: lost_from_wire(lost.reason)?,
                at: Timestamp(lost.at_ms),
            },
            HostBody::SpawnFailed(f) => HostEvent::SpawnFailed(failure_from_wire(f.reason)?),
            HostBody::CropItem(_) | HostBody::CropAssetPart(_) => {
                return Err(ConvertError::Invalid {
                    field: "body",
                    reason: "a CROP message (host 1.3), not a run event".into(),
                });
            }
            HostBody::Hello(_)
            | HostBody::Status(_)
            | HostBody::Credit(_)
            | HostBody::Screen(_)
            | HostBody::Completions(_)
            | HostBody::ClipboardWrite(_)
            | HostBody::PathTranslated(_)
            | HostBody::LinkResolved(_) => {
                return Err(ConvertError::Invalid {
                    field: "body",
                    reason: "not a reliable host event".into(),
                });
            }
        };
        Ok(event)
    }
}

impl TryFrom<&HostCommand> for DaemonBody {
    type Error = ConvertError;

    fn try_from(command: &HostCommand) -> Result<Self, ConvertError> {
        Ok(match command {
            HostCommand::Launch { launch, size, raw_run } => DaemonBody::Launch(pb::Launch {
                launch: Some(launch.try_into()?),
                size: Some((*size).into()),
                raw_run: optional_id_bytes(*raw_run),
            }),
            HostCommand::SubmitRun { run, text } => {
                DaemonBody::SubmitRun(pb::SubmitRun { run: run.to_wire(), text: text.clone() })
            }
            HostCommand::Input { run, seq, event } => DaemonBody::Input(pb::Input {
                run: run.to_wire(),
                seq: *seq,
                event: Some(event.into()),
            }),
            HostCommand::Resize(size) => {
                DaemonBody::Resize(pb::Resize { size: Some((*size).into()) })
            }
            HostCommand::Interrupt(run) => {
                DaemonBody::Interrupt(pb::Interrupt { run: run.to_wire() })
            }
            HostCommand::Terminate => DaemonBody::Terminate(pb::Terminate {}),
            HostCommand::Kill => DaemonBody::Kill(pb::Kill {}),
            HostCommand::WatchScreen { run, watch } => {
                DaemonBody::WatchScreen(pb::WatchScreen { run: run.to_wire(), watch: *watch })
            }
        })
    }
}

impl TryFrom<DaemonBody> for HostCommand {
    type Error = ConvertError;

    fn try_from(body: DaemonBody) -> Result<Self, ConvertError> {
        let size =
            |size: Option<crate::common::pb::TerminalSize>| -> Result<TerminalSize, ConvertError> {
                size.ok_or(ConvertError::Missing("size"))?.try_into()
            };
        Ok(match body {
            DaemonBody::Launch(l) => {
                let launch: LaunchSpec =
                    l.launch.ok_or(ConvertError::Missing("launch"))?.try_into()?;
                // Required for a Raw launch; a Full or Prompt launch may name its fallback run.
                let raw_run = optional_id("raw_run", &l.raw_run)?;
                if raw_run.is_none() && launch.level == KernelLevel::Raw {
                    return Err(ConvertError::Missing("raw_run"));
                }
                HostCommand::Launch { launch, size: size(l.size)?, raw_run }
            }
            DaemonBody::SubmitRun(s) => {
                HostCommand::SubmitRun { run: id("run", &s.run)?, text: s.text }
            }
            DaemonBody::Input(i) => HostCommand::Input {
                run: id("run", &i.run)?,
                seq: i.seq,
                event: i.event.ok_or(ConvertError::Missing("event"))?.try_into()?,
            },
            DaemonBody::Resize(r) => HostCommand::Resize(size(r.size)?),
            DaemonBody::Interrupt(i) => HostCommand::Interrupt(id("run", &i.run)?),
            DaemonBody::Terminate(_) => HostCommand::Terminate,
            DaemonBody::Kill(_) => HostCommand::Kill,
            DaemonBody::WatchScreen(w) => {
                HostCommand::WatchScreen { run: id("run", &w.run)?, watch: w.watch }
            }
            DaemonBody::Error(_)
            | DaemonBody::HelloAck(_)
            | DaemonBody::Credit(_)
            | DaemonBody::Ack(_)
            | DaemonBody::Complete(_)
            | DaemonBody::ClipboardDecision(_)
            | DaemonBody::TranslatePath(_)
            | DaemonBody::ResolveLink(_) => {
                return Err(ConvertError::Invalid {
                    field: "body",
                    reason: "not a host command".into(),
                });
            }
        })
    }
}

/// A question for the kernel's completion system (host 1.1, spec §4.8): `complete`. The
/// session host answers each with exactly one [`CompletionReply`] of the same `req` on the
/// connection it came from (see the header of `host.proto` for who waits for whom).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionQuery {
    /// Chosen by the daemon: non-zero and unique per connection.
    pub req: u64,
    /// The input editor's text around the cursor.
    pub text: CompletionRequest,
}

impl From<&CompletionQuery> for pb::Complete {
    fn from(query: &CompletionQuery) -> Self {
        pb::Complete {
            req: query.req,
            before: query.text.before.clone(),
            after: query.text.after.clone(),
        }
    }
}

impl TryFrom<pb::Complete> for CompletionQuery {
    type Error = ConvertError;

    fn try_from(complete: pb::Complete) -> Result<Self, ConvertError> {
        if complete.req == 0 {
            return Err(ConvertError::OutOfRange("req"));
        }
        let text = CompletionRequest { before: complete.before, after: complete.after };
        text.validate()
            .map_err(|e| ConvertError::Invalid { field: "complete", reason: e.to_string() })?;
        Ok(CompletionQuery { req: complete.req, text })
    }
}

/// The session host's answer to a [`CompletionQuery`] (host 1.1): `completions`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionReply {
    /// The question's `req`.
    pub req: u64,
    /// [`KernelCompletion::Answered`] with the kernel's items (all of source
    /// [`CompletionSource::Kernel`]), or [`KernelCompletion::Busy`] or
    /// [`KernelCompletion::Unavailable`] with none. Never [`KernelCompletion::TimedOut`]: the
    /// deadline is the daemon's.
    pub completions: Completions,
}

impl CompletionReply {
    /// The answer while a run is handed over or another completion is outstanding.
    #[must_use]
    pub fn busy(req: u64) -> Self {
        Self::without_items(req, KernelCompletion::Busy)
    }

    /// The answer of a kernel that cannot complete (Prompt or Raw level, no completion).
    #[must_use]
    pub fn unavailable(req: u64) -> Self {
        Self::without_items(req, KernelCompletion::Unavailable)
    }

    fn without_items(req: u64, kernel: KernelCompletion) -> Self {
        Self { req, completions: Completions { items: Vec::new(), truncated: false, kernel } }
    }
}

/// An answer as the host sends it: the items cut to fit one frame
/// ([`completion_items_to_wire`]); `truncated` also when they were cut here.
impl From<&CompletionReply> for pb::Completions {
    fn from(reply: &CompletionReply) -> Self {
        let (items, cut) = completion_items_to_wire(&reply.completions.items);
        pb::Completions {
            req: reply.req,
            kernel: kernel_completion_to_wire(reply.completions.kernel),
            items,
            truncated: reply.completions.truncated || cut,
        }
    }
}

impl TryFrom<pb::Completions> for CompletionReply {
    type Error = ConvertError;

    fn try_from(reply: pb::Completions) -> Result<Self, ConvertError> {
        let completions = Completions {
            items: reply.items.into_iter().map(TryInto::try_into).collect::<Result<_, _>>()?,
            truncated: reply.truncated,
            kernel: kernel_completion_from_wire(reply.kernel)?,
        };
        let invalid = |reason: &str| ConvertError::Invalid {
            field: "completions",
            reason: reason.to_owned(),
        };
        if reply.req == 0 {
            return Err(ConvertError::OutOfRange("req"));
        }
        if completions.kernel == KernelCompletion::TimedOut {
            return Err(invalid("a session host never times out"));
        }
        if completions.items.iter().any(|item| item.source != CompletionSource::Kernel) {
            return Err(invalid("a session host sends only the kernel's items"));
        }
        // Kernel items only when the kernel answered.
        completions.validate().map_err(|e| invalid(&e.to_string()))?;
        Ok(CompletionReply { req: reply.req, completions })
    }
}

// ---------------------------------------------------------------------------------------------
// Host 1.3: a WSL2 kernel's identity, CROP messages, path and link questions
// ---------------------------------------------------------------------------------------------

/// How a WSL2 kernel runs and who it runs as (host 1.3 `kernel_hello`; spec §6.10), as the
/// domain has it. The identity is untrusted text from the distribution (spec §12.1).
pub use console_domain::kernel::{WslFallbackReason, WslIdentity, WslKernel};

/// Checked ([`WslIdentity::is_valid`]).
impl TryFrom<pb::WslIdentity> for WslIdentity {
    type Error = ConvertError;

    fn try_from(wsl: pb::WslIdentity) -> Result<Self, ConvertError> {
        let wsl = WslIdentity { user: wsl.user, shell: wsl.shell };
        if !wsl.is_valid() {
            return Err(ConvertError::Invalid {
                field: "wsl",
                reason: "user or shell out of bounds".into(),
            });
        }
        Ok(wsl)
    }
}

/// A WSL2 kernel's hello facts on the wire (`kernel_hello.wsl` and `.fallback`): an identity
/// that fails its bounds is dropped, so the reliable hello never carries one a daemon refuses.
fn wsl_kernel_to_wire(
    wsl: Option<&WslKernel>,
) -> (Option<pb::WslIdentity>, Option<crate::common::pb::WslFallback>) {
    let Some(wsl) = wsl else { return (None, None) };
    let identity = wsl.identity.as_ref().filter(|identity| identity.is_valid()).map(|identity| {
        pb::WslIdentity { user: identity.user.clone(), shell: identity.shell.clone() }
    });
    (identity, wsl.fallback.map(crate::common::convert::wsl_fallback_to_wire))
}

/// A hello's WSL2 facts read back: an identity out of bounds reads as absent (presentation only:
/// the reliable hello is never refused for it); a fallback of an unknown mode or reason reads
/// as one of an unknown reason (`wsl_fallback_from_wire`); a fallback comes without an
/// identity.
fn wsl_kernel_from_wire(
    identity: Option<pb::WslIdentity>,
    fallback: Option<crate::common::pb::WslFallback>,
) -> Result<Option<WslKernel>, ConvertError> {
    let fallback = fallback.map(crate::common::convert::wsl_fallback_from_wire);
    if fallback.is_some() && identity.is_some() {
        return Err(ConvertError::Invalid {
            field: "fallback",
            reason: "a kernel in fallback mode has no agent identity".into(),
        });
    }
    let identity = identity.and_then(|identity| WslIdentity::try_from(identity).ok());
    Ok((identity.is_some() || fallback.is_some()).then_some(WslKernel { identity, fallback }))
}

/// A CROP item as the session host relays it (host 1.3 `crop_item`; ADR-115).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CropItem {
    /// Chosen by the host, so that a resent item is recognised.
    pub id: ItemId,
    /// The run in progress when the producer submitted it; `None`: an `Output` cell.
    pub run: Option<RunId>,
    /// Its kind ([`console_domain::item::valid_kind`]).
    pub kind: String,
    /// Its kind's schema version.
    pub schema_version: u32,
    /// The whole fallback text.
    pub fallback_text: String,
    /// The payload, JSON text; empty for an error item.
    pub payload: String,
    /// Valid as far as the host's validation goes, or an error item with its reason.
    pub state: ItemState,
    /// Assets the host sent before, complete.
    pub assets: Vec<AssetRef>,
    /// The producer's process ID from the endpoint's peer credentials.
    pub producer_pid: Option<u32>,
    /// When the producer submitted it.
    pub at: Timestamp,
}

impl CropItem {
    /// Checks what the daemon checks again before it stores an item ([`OutputItem::validate`]
    /// rules): the kind, the content within the CROP message limit ([`validate_content`]), an
    /// error item with a bounded reason and no payload, and at most [`MAX_ITEM_ASSETS`] valid
    /// assets, each listed once.
    pub fn validate(&self) -> Result<(), ConvertError> {
        let invalid = |reason: String| ConvertError::Invalid { field: "crop_item", reason };
        if !valid_kind(&self.kind) {
            return Err(invalid(ItemError::BadKind.to_string()));
        }
        validate_content(&self.payload, &self.fallback_text).map_err(|e| invalid(e.to_string()))?;
        if let ItemState::Error(reason) = &self.state {
            let bounded = !reason.is_empty()
                && reason.len() <= MAX_ITEM_ERROR_BYTES
                && !has_control_chars(reason);
            if !bounded || !self.payload.is_empty() {
                return Err(invalid(ItemError::BadError.to_string()));
            }
        }
        let distinct: std::collections::BTreeSet<AssetId> =
            self.assets.iter().map(|asset| asset.id).collect();
        if self.assets.len() > MAX_ITEM_ASSETS || distinct.len() != self.assets.len() {
            return Err(invalid(ItemError::TooManyAssets.to_string()));
        }
        for asset in &self.assets {
            asset.validate().map_err(|e| invalid(e.to_string()))?;
        }
        Ok(())
    }

    /// The item as the session host may send it (host.md "Rich output (1.3)": the host encodes
    /// only valid messages): itself when it passes [`CropItem::validate`]; otherwise an ERROR
    /// item that keeps its ID, run, time, and producer, with the reason (the error item's own
    /// when it had a valid one), its fallback text made valid ([`sanitize_fallback_text`]), its
    /// kind when valid and [`ERROR_ITEM_KIND`] otherwise, and no payload and no assets.
    #[must_use]
    pub fn sanitized(&self) -> CropItem {
        let Err(error) = self.validate() else { return self.clone() };
        let reason = match &self.state {
            ItemState::Error(reason) => reason.clone(),
            ItemState::Ok => error.to_string(),
        };
        CropItem {
            kind: if valid_kind(&self.kind) {
                self.kind.clone()
            } else {
                ERROR_ITEM_KIND.to_owned()
            },
            fallback_text: sanitize_fallback_text(&self.fallback_text),
            payload: String::new(),
            state: ItemState::Error(sanitize_error_reason(&reason)),
            assets: Vec::new(),
            ..self.clone()
        }
    }

    /// The item as the daemon attaches it, given the assets it holds (`held`, by ID): itself when
    /// every asset it names was uploaded by `kernel_session` (the host's own) and is complete,
    /// with the size and media type the item gives. Otherwise an ERROR item without assets or
    /// payload: an asset that is missing, incomplete, another session's, or of another size or
    /// media type is never served for it (host.md "Rich output (1.3)").
    #[must_use]
    pub fn with_assets_checked(
        self,
        kernel_session: KernelSessionId,
        held: impl Fn(AssetId) -> Option<UploadedAsset>,
    ) -> CropItem {
        let usable = |asset: &AssetRef| {
            held(asset.id).is_some_and(|up| {
                up.complete
                    && up.kernel_session == kernel_session
                    && up.size == asset.size
                    && up.media_type == asset.media_type
            })
        };
        if self.assets.iter().all(usable) {
            return self;
        }
        CropItem {
            payload: String::new(),
            state: ItemState::Error("an asset of the item is missing or incomplete".into()),
            assets: Vec::new(),
            ..self
        }
    }

    /// The descriptor the daemon keeps of it once attached to `target` (its run, or the
    /// `Output` cell the daemon chose), for `kernel_session`.
    #[must_use]
    pub fn descriptor(&self, kernel_session: KernelSessionId, target: OutputSource) -> OutputItem {
        OutputItem {
            id: self.id,
            target,
            kind: self.kind.clone(),
            schema_version: self.schema_version,
            fallback_preview: fallback_preview(&self.fallback_text).to_owned(),
            fallback_bytes: u64::try_from(self.fallback_text.len()).unwrap_or(u64::MAX),
            state: self.state.clone(),
            payload_bytes: u64::try_from(self.payload.len()).unwrap_or(u64::MAX),
            assets: self.assets.clone(),
            provenance: Provenance {
                kernel_session,
                run: self.run,
                producer_pid: self.producer_pid,
            },
            created_at: self.at,
        }
    }
}

/// A part of a CROP asset (host 1.3 `crop_asset_part`): parts come in order, each continuing
/// where the one before ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CropAssetPart {
    /// Chosen by the host.
    pub asset: AssetId,
    /// The sum of the earlier parts' lengths.
    pub offset: u64,
    /// 1 byte to [`MAX_ASSET_PART_BYTES`].
    pub data: Vec<u8>,
    /// The asset's whole size: at most [`MAX_ASSET_BYTES`], the same in every part.
    pub size: u64,
    /// Its media type, the producer's ([`valid_media_type`]), the same in every part.
    pub media_type: String,
}

impl CropAssetPart {
    /// Checks the bounds: a part of 1 byte to [`MAX_ASSET_PART_BYTES`] within an asset of at most
    /// [`MAX_ASSET_BYTES`], of a valid media type.
    pub fn validate(&self) -> Result<(), ConvertError> {
        let len = u64::try_from(self.data.len()).unwrap_or(u64::MAX);
        let fits = !self.data.is_empty()
            && self.data.len() <= MAX_ASSET_PART_BYTES
            && self.size <= MAX_ASSET_BYTES
            && self.offset.checked_add(len).is_some_and(|end| end <= self.size)
            && valid_media_type(&self.media_type);
        if fits { Ok(()) } else { Err(ConvertError::OutOfRange("crop_asset_part")) }
    }

    /// Whether this part completes its asset.
    #[must_use]
    pub fn completes(&self) -> bool {
        self.offset.saturating_add(u64::try_from(self.data.len()).unwrap_or(u64::MAX)) == self.size
    }
}

/// What the daemon holds of an asset a session host sent in parts (host 1.3), as
/// [`CropItem::with_assets_checked`] needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadedAsset {
    /// The kernel session of the host connection its parts came on.
    pub kernel_session: KernelSessionId,
    /// Its media type, as its parts gave it.
    pub media_type: String,
    /// Its size, as its parts gave it.
    pub size: u64,
    /// Every byte has arrived. The daemon drops an asset that is incomplete when an item naming
    /// it arrives, or when its kernel session ends; `fetch_asset` never serves one.
    pub complete: bool,
}

/// A reliable CROP message of the session host (host 1.3): ordered with the run events in the
/// one reliable sequence ([`is_reliable`]), credited, consumed once written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CropMessage {
    /// An item, after the assets it names.
    Item(CropItem),
    /// A part of an asset.
    AssetPart(CropAssetPart),
}

/// The wire form of `item` as it is, valid or not (the encoder sends only [`CropItem::sanitized`]
/// items).
fn crop_item_to_wire(item: &CropItem) -> pb::CropItem {
    let (state, error) = item_state_to_wire(&item.state);
    pb::CropItem {
        id: item.id.to_wire(),
        run: optional_id_bytes(item.run),
        kind: item.kind.clone(),
        schema_version: item.schema_version,
        fallback_text: item.fallback_text.clone(),
        payload: item.payload.clone(),
        state,
        error,
        assets: item.assets.iter().map(Into::into).collect(),
        producer_pid: item.producer_pid,
        at_ms: item.at.0,
    }
}

/// The wire form of `part` as it is, valid or not.
fn crop_asset_part_to_wire(part: &CropAssetPart) -> pb::CropAssetPart {
    pb::CropAssetPart {
        asset: part.asset.to_wire(),
        offset: part.offset,
        data: part.data.clone(),
        size: part.size,
        media_type: part.media_type.clone(),
    }
}

/// Encodes a CROP message as the session host sends it: only valid messages. An item is sent
/// [`CropItem::sanitized`] (an invalid one becomes an ERROR item); an asset part that fails
/// [`CropAssetPart::validate`] is refused and never sent (its asset stays incomplete, so an
/// item naming it becomes an ERROR item, [`CropItem::with_assets_checked`]).
impl TryFrom<&CropMessage> for HostBody {
    type Error = ConvertError;

    fn try_from(message: &CropMessage) -> Result<Self, ConvertError> {
        Ok(match message {
            CropMessage::Item(item) => HostBody::CropItem(crop_item_to_wire(&item.sanitized())),
            CropMessage::AssetPart(part) => {
                part.validate()?;
                HostBody::CropAssetPart(crop_asset_part_to_wire(part))
            }
        })
    }
}

/// What the daemon does with a reliable CROP message (host 1.3; host.md "Rich output (1.3)"): it
/// acknowledges every one in its sequence and never ends the connection for one, so no producer
/// can wedge its session. A message it finds invalid is dropped; so is an item whose run or cell
/// is gone (resent after a restart) or not of the host's kernel session, which
/// `console_domain::document::Document::add_item` refuses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CropReceipt {
    /// Valid: store the asset part, or attach the item.
    Store(CropMessage),
    /// Invalid (a host of another build or limits, or a bug): acknowledge it, drop it, and log
    /// why without its content.
    Drop(ConvertError),
}

impl CropReceipt {
    /// Reads the body of a reliable CROP message ([`CropMessage::try_from`]).
    #[must_use]
    pub fn read(body: HostBody) -> CropReceipt {
        match CropMessage::try_from(body) {
            Ok(message) => CropReceipt::Store(message),
            Err(error) => CropReceipt::Drop(error),
        }
    }

    /// When the message's credit returns: once written for one to store, at once for one
    /// dropped (a new message; a duplicate's is [`host_data_consumption`]'s `Now`).
    #[must_use]
    pub fn consumption(&self) -> Consumption {
        match self {
            CropReceipt::Store(_) => Consumption::WhenFlushed,
            CropReceipt::Drop(_) => Consumption::Now,
        }
    }
}

/// Checked ([`CropItem::validate`], [`CropAssetPart::validate`]): the daemon validates again
/// what the host validated (spec §12.1).
impl TryFrom<HostBody> for CropMessage {
    type Error = ConvertError;

    fn try_from(body: HostBody) -> Result<Self, ConvertError> {
        Ok(match body {
            HostBody::CropItem(item) => {
                if item.assets.len() > MAX_ITEM_ASSETS {
                    return Err(ConvertError::OutOfRange("assets"));
                }
                let item = CropItem {
                    id: id("id", &item.id)?,
                    run: optional_id("run", &item.run)?,
                    kind: item.kind,
                    schema_version: item.schema_version,
                    fallback_text: item.fallback_text,
                    payload: item.payload,
                    state: item_state_from_wire(item.state, item.error)?,
                    assets: item.assets.into_iter().map(TryInto::try_into).collect::<Result<
                        _,
                        ConvertError,
                    >>(
                    )?,
                    producer_pid: item.producer_pid,
                    at: Timestamp(item.at_ms),
                };
                item.validate()?;
                CropMessage::Item(item)
            }
            HostBody::CropAssetPart(part) => {
                let part = CropAssetPart {
                    asset: id("asset", &part.asset)?,
                    offset: part.offset,
                    data: part.data,
                    size: part.size,
                    media_type: part.media_type,
                };
                part.validate()?;
                CropMessage::AssetPart(part)
            }
            _ => {
                return Err(ConvertError::Invalid {
                    field: "body",
                    reason: "not a CROP message".into(),
                });
            }
        })
    }
}

/// How a session host answered a path or link question (host 1.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution<T> {
    /// Answered.
    Found(T),
    /// The path or URI has no form there.
    None,
    /// This session cannot answer: not a WSL2 session, no agent, or the agent failed.
    Unavailable,
}

/// A question for the session host: the path in another environment (host 1.3
/// `translate_path`). The path is absolute ([`EnvPath::check_absolute`]) in both directions, and
/// the agent passes it to `wslpath` as data (no shell, after `--`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathQuery {
    /// Chosen by the daemon: non-zero and unique per connection.
    pub req: u64,
    /// The path.
    pub path: EnvPath,
    /// The environment wanted.
    pub to: ExecEnv,
}

impl TryFrom<&PathQuery> for pb::TranslatePath {
    type Error = ConvertError;

    fn try_from(query: &PathQuery) -> Result<Self, ConvertError> {
        absolute(&query.path)?;
        Ok(pb::TranslatePath {
            req: query.req,
            path: Some((&query.path).try_into()?),
            to: Some((&query.to).into()),
        })
    }
}

impl TryFrom<pb::TranslatePath> for PathQuery {
    type Error = ConvertError;

    fn try_from(query: pb::TranslatePath) -> Result<Self, ConvertError> {
        if query.req == 0 {
            return Err(ConvertError::OutOfRange("req"));
        }
        let path: EnvPath = query.path.ok_or(ConvertError::Missing("path"))?.try_into()?;
        absolute(&path)?;
        Ok(PathQuery {
            req: query.req,
            path,
            to: query.to.ok_or(ConvertError::Missing("to"))?.try_into()?,
        })
    }
}

/// [`EnvPath::check_absolute`] as a conversion error.
pub(crate) fn absolute(path: &EnvPath) -> Result<(), ConvertError> {
    path.check_absolute()
        .map_err(|e| ConvertError::Invalid { field: "path", reason: e.to_string() })
}

/// A question for the session host: the file a `file:` URI names (host 1.3 `resolve_link`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkQuery {
    /// Chosen by the daemon: non-zero and unique per connection.
    pub req: u64,
    /// The URI ([`crate::client::is_file_uri`]).
    pub uri: String,
}

impl From<&LinkQuery> for pb::ResolveLink {
    fn from(query: &LinkQuery) -> Self {
        pb::ResolveLink { req: query.req, uri: query.uri.clone() }
    }
}

impl TryFrom<pb::ResolveLink> for LinkQuery {
    type Error = ConvertError;

    fn try_from(query: pb::ResolveLink) -> Result<Self, ConvertError> {
        if query.req == 0 {
            return Err(ConvertError::OutOfRange("req"));
        }
        if !crate::client::is_file_uri(&query.uri) {
            return Err(ConvertError::Invalid { field: "uri", reason: "not a file URI".into() });
        }
        Ok(LinkQuery { req: query.req, uri: query.uri })
    }
}

fn resolution_to_wire<T>(resolution: &Resolution<T>) -> i32 {
    let wire = match resolution {
        Resolution::Found(_) => pb::Resolution::Ok,
        Resolution::None => pb::Resolution::None,
        Resolution::Unavailable => pb::Resolution::Unavailable,
    };
    wire as i32
}

/// A value the receiver does not know reads as unavailable.
fn resolution_from_wire<T>(
    resolution: i32,
    found: impl FnOnce() -> Result<T, ConvertError>,
) -> Result<Resolution<T>, ConvertError> {
    Ok(match pb::Resolution::try_from(resolution) {
        Ok(pb::Resolution::Ok) => Resolution::Found(found()?),
        Ok(pb::Resolution::None) => Resolution::None,
        Ok(pb::Resolution::Unavailable | pb::Resolution::Unspecified) | Err(_) => {
            Resolution::Unavailable
        }
    })
}

/// The answer to a [`PathQuery`] (host 1.3 `path_translated`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathAnswer {
    /// The question's `req`.
    pub req: u64,
    /// The path in the environment asked for.
    pub resolution: Resolution<EnvPath>,
}

impl TryFrom<&PathAnswer> for pb::PathTranslated {
    type Error = ConvertError;

    fn try_from(answer: &PathAnswer) -> Result<Self, ConvertError> {
        let path = match &answer.resolution {
            Resolution::Found(path) => Some(path.try_into()?),
            Resolution::None | Resolution::Unavailable => None,
        };
        Ok(pb::PathTranslated {
            req: answer.req,
            resolution: resolution_to_wire(&answer.resolution),
            path,
        })
    }
}

impl TryFrom<pb::PathTranslated> for PathAnswer {
    type Error = ConvertError;

    fn try_from(answer: pb::PathTranslated) -> Result<Self, ConvertError> {
        if answer.req == 0 {
            return Err(ConvertError::OutOfRange("req"));
        }
        let path = answer.path;
        let resolution = resolution_from_wire(answer.resolution, || {
            path.ok_or(ConvertError::Missing("path"))?.try_into()
        })?;
        Ok(PathAnswer { req: answer.req, resolution })
    }
}

/// The answer to a [`LinkQuery`] (host 1.3 `link_resolved`): the path in the distribution, and
/// its Windows form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkAnswer {
    /// The question's `req`.
    pub req: u64,
    /// The file the link names.
    pub resolution: Resolution<crate::client::ResolvedLink>,
}

/// Encoded as the host sends it: a found link that is not a local file
/// ([`crate::client::ResolvedLink::validate`]) is sent as NONE, never as a path a click would
/// open over the network.
impl TryFrom<&LinkAnswer> for pb::LinkResolved {
    type Error = ConvertError;

    fn try_from(answer: &LinkAnswer) -> Result<Self, ConvertError> {
        let (resolution, path, host_path) = match &answer.resolution {
            Resolution::Found(link) if link.validate().is_ok() => (
                pb::Resolution::Ok,
                Some((&link.path).try_into()?),
                Some((&link.host_path).try_into()?),
            ),
            Resolution::Found(_) | Resolution::None => (pb::Resolution::None, None, None),
            Resolution::Unavailable => (pb::Resolution::Unavailable, None, None),
        };
        Ok(pb::LinkResolved { req: answer.req, resolution: resolution as i32, path, host_path })
    }
}

impl TryFrom<pb::LinkResolved> for LinkAnswer {
    type Error = ConvertError;

    fn try_from(answer: pb::LinkResolved) -> Result<Self, ConvertError> {
        if answer.req == 0 {
            return Err(ConvertError::OutOfRange("req"));
        }
        let (path, host_path) = (answer.path, answer.host_path);
        let resolution = resolution_from_wire(answer.resolution, || {
            crate::client::pb::ResolvedLink { path, host_path }.try_into()
        })?;
        Ok(LinkAnswer { req: answer.req, resolution })
    }
}

#[cfg(test)]
#[path = "host_tests.rs"]
mod tests;

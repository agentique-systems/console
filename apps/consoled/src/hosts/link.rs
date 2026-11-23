//! The daemon's side of the host protocol, sans I/O (spec §6.3, §6.5, §6.8, §10.2).
//!
//! A [`Link`] is one daemon connection to one session host. It answers the host's `hello`,
//! checks its `status`, and then keeps the daemon's half of the rules of `docs/protocols/host.md`:
//!
//! * **Reliability.** [`Link::resume`] tells the host what the daemon's store holds (`ack`);
//!   reliable messages after that arrive in order, a resent duplicate is dropped (and its credit
//!   returned at once), and a gap is a protocol error ([`ReliableReceiver`]). The caller stores a
//!   new message, then acknowledges it ([`Link::ack`]); spec §10.2: acknowledge after flush.
//! * **Flow control.** The output window opens at [`Link::resume`]; `output` credit returns when
//!   the caller says its lines are written to their chunk files ([`Link::consumed`], ADR-114:
//!   before they are durable, which only the acknowledgement says), `screen` credit at once. Input
//!   is sent only within the host's window: with sequence numbers that continue from
//!   `status.last_input_seq` ([`Link::input`]), or with the number the daemon's serving layer
//!   assigned ([`Link::input_with_seq`], spec §4.6).
//! * **Completion** (host protocol 1.1): `complete` goes only to a host that speaks 1.1
//!   ([`Link::complete`]), and only such a host may send `completions`.
//! * **Clipboard** (host protocol 1.2): the caller tells a host of 1.2 the daemon's verdict on
//!   its OSC 52 writes after it resumed the connection, and whenever the verdict changes
//!   ([`Link::clipboard_verdict`]). A `clipboard_write` is consumed on receipt and handed to
//!   the caller ([`FromHost::Clipboard`]), which decides; a malformed one is dropped and, when
//!   the host asked with it, answered undecided, so the host may ask again. Neither reaches a
//!   host below 1.2, and such a host may send no write.
//! * **CROP** (host protocol 1.3): `crop_item` and `crop_asset_part` are reliable messages of
//!   the one sequence, read again with `CropReceipt::read` ([`FromHost::Crop`]); one found
//!   invalid comes out as a drop to acknowledge, never as a protocol error, so no producer wedges
//!   its session (host.md "Rich output (1.3)"). A host below 1.3 may send none.
//!
//! It is sans I/O: the session host's engine tests drive it with in-memory queues, and
//! [`super::HostConnection`] drives it over the host's endpoint.

use std::collections::VecDeque;

use console_domain::clipboard::{ClipboardVerdict, ClipboardWrite};
use console_domain::ids::{KernelSessionId, RunId};
use console_domain::input::InputEvent;
use console_domain::screen::ScreenUpdate;
use console_protocol::common::ConvertError;
use console_protocol::common::error::RemoteError;
use console_protocol::common::handshake::{
    AcceptedHello, DaemonInstanceId, HandshakeError, accept_hello, hello_ack, refusal,
};
use console_protocol::host::{
    self, CompletionQuery, CompletionReply, CreditError, CropReceipt, DAEMON_UNFLUSHED_BUDGET,
    Delivery, HostCommand, HostEvent, HostStatus, InputSequence, LinkAnswer, LinkQuery, PathAnswer,
    PathQuery, ReliableReceiver, SequenceGap, Window, pb,
};
use console_protocol::{Channel, ProtocolVersion};
use prost::Message;

use pb::daemon_message::Body as DaemonBody;
use pb::host_message::Body as HostBody;

/// Who the daemon is, as it introduces itself to a host (spec §7.2 handshake).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonIdentity {
    /// The daemon's version string.
    pub version: String,
    /// The release channel it serves.
    pub channel: Channel,
    /// Its instance ID (random per daemon process).
    pub instance: DaemonInstanceId,
    /// The host protocol versions it serves: [`host::DAEMON_SUPPORTED`] in a release build.
    pub supported: Vec<ProtocolVersion>,
}

impl DaemonIdentity {
    /// An identity for `channel` with a fresh instance ID and this build's host protocol
    /// versions.
    #[must_use]
    pub fn new(version: impl Into<String>, channel: Channel) -> Self {
        Self {
            version: version.into(),
            channel,
            instance: DaemonInstanceId::new(),
            supported: host::DAEMON_SUPPORTED.to_vec(),
        }
    }
}

/// A violation of the host protocol, or a refused handshake. Every one ends the connection.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LinkError {
    /// The host's `hello` was refused; the error that was sent to it says why.
    #[error("the host's handshake was refused: {0}")]
    Refused(#[from] HandshakeError),
    /// The host serves another kernel session than expected.
    #[error("the host serves kernel session {got}, not {expected}")]
    WrongSession {
        /// The kernel session expected.
        expected: KernelSessionId,
        /// The one the host named.
        got: KernelSessionId,
    },
    /// A message did not convert.
    #[error(transparent)]
    Convert(#[from] ConvertError),
    /// A reliable message arrived out of order.
    #[error(transparent)]
    Gap(#[from] SequenceGap),
    /// The credit window was violated.
    #[error(transparent)]
    Credit(#[from] CreditError),
    /// The host sent an error or a malformed message.
    #[error(transparent)]
    Remote(#[from] RemoteError),
    /// A message that is not valid at this point of the connection.
    #[error("unexpected: {0}")]
    Unexpected(&'static str),
    /// The caller asked for something the connection cannot do now.
    #[error("not possible now: {0}")]
    Misuse(&'static str),
    /// An input event does not fit the host's window yet; send it after the host returned
    /// credit.
    #[error("no input credit")]
    NoCredit,
}

/// Something the caller has to deal with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FromHost {
    /// The host's status, once per connection, right after the handshake. Call
    /// [`Link::resume`] next.
    Status(HostStatus),
    /// A new reliable message: store it, then acknowledge `seq` ([`Link::ack`]) and, for
    /// `output`, return `credit` once its lines are written ([`Link::consumed`]). `credit` is 0
    /// for every other kind.
    Event {
        /// Its sequence number.
        seq: u64,
        /// The message.
        event: HostEvent,
        /// The bytes of credit it took; returned with [`Link::consumed`].
        credit: u64,
    },
    /// A live-screen update (its credit is returned at once).
    Screen(ScreenUpdate),
    /// The host opened its input window or returned input credit: this many bytes of input may
    /// be sent now (queued input can go out).
    InputCredit(u64),
    /// The answer to a `complete` (host protocol 1.1, spec §4.8).
    Completions(CompletionReply),
    /// A program asked to write the clipboard (OSC 52, host protocol 1.2): the daemon decides
    /// (`console_domain::clipboard::ClipboardSession`) and answers with
    /// [`Link::clipboard_verdict`] where its verdict changes. Its credit is returned already.
    Clipboard(ClipboardWrite),
    /// A new reliable CROP message (host 1.3), read again: one to store, or one to drop. Either
    /// is acknowledged once what came before it is durable; `credit` is the output credit it
    /// took (`CropReceipt::consumption`: once written for one to store).
    Crop {
        /// Its sequence number.
        seq: u64,
        /// What to do with it.
        receipt: CropReceipt,
        /// The credit it took.
        credit: u64,
    },
    /// The answer to a `translate_path` (host protocol 1.3, spec §13.4) with its `req`.
    PathAnswer(PathAnswer),
    /// The answer to a `resolve_link` (host protocol 1.3) with its `req`.
    LinkAnswer(LinkAnswer),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Waiting for the host's `hello`.
    Hello,
    /// Waiting for its `status`.
    Status,
    /// Status received; [`Link::resume`] not called yet.
    Resume,
    /// Everything flows.
    Ready,
}

/// One daemon connection to one session host, sans I/O. Feed it every message the host sends
/// ([`Link::receive`]) and send everything [`Link::poll_message`] returns, in order.
#[derive(Debug)]
pub struct Link {
    identity: DaemonIdentity,
    expected: Option<KernelSessionId>,
    phase: Phase,
    accepted: Option<AcceptedHello>,
    status: Option<HostStatus>,
    receiver: ReliableReceiver,
    window: Option<Window>,
    input_credit: host::Credit,
    input_order: InputSequence,
    out: VecDeque<pb::DaemonMessage>,
    credit_to_return: u64,
    /// The sequence number of the session's last reliable message (`kernel_exited` or
    /// `spawn_failed`), once received on this connection.
    ended: Option<u64>,
    /// Everything through this sequence number is acknowledged on this connection.
    acked: u64,
    /// The clipboard verdict told last on this connection.
    told: Option<ClipboardVerdict>,
}

fn daemon_message(body: DaemonBody) -> pb::DaemonMessage {
    pb::DaemonMessage { body: Some(body) }
}

impl Link {
    /// A new connection. `expected` is the kernel session the daemon believes the host serves;
    /// a host that names another one is refused.
    #[must_use]
    pub fn new(identity: DaemonIdentity, expected: Option<KernelSessionId>) -> Self {
        Self {
            identity,
            expected,
            phase: Phase::Hello,
            accepted: None,
            status: None,
            receiver: ReliableReceiver::new(0),
            window: None,
            input_credit: host::Credit::new(),
            input_order: InputSequence::default(),
            out: VecDeque::new(),
            credit_to_return: 0,
            ended: None,
            acked: 0,
            told: None,
        }
    }

    /// Whether the end of the host's session (`kernel_exited` or `spawn_failed`) was received
    /// on this connection and is acknowledged. The host then has nothing reliable left to send
    /// and exits; a frame it wrote last may be cut off on the way (a named-pipe write still in
    /// flight when the host exits is cancelled), so the end of the connection, even inside a
    /// frame, is the normal end (`docs/protocols/host.md` "End of a session").
    #[must_use]
    pub fn session_acknowledged(&self) -> bool {
        self.ended.is_some_and(|ended| self.acked >= ended)
    }

    /// The version both sides speak, once the handshake is done.
    #[must_use]
    pub fn negotiated(&self) -> Option<ProtocolVersion> {
        self.accepted.as_ref().map(|accepted| accepted.negotiated)
    }

    /// The host's status, once received.
    #[must_use]
    pub fn status(&self) -> Option<&HostStatus> {
        self.status.as_ref()
    }

    /// The last reliable sequence number received.
    #[must_use]
    pub fn received_through(&self) -> u64 {
        self.receiver.last()
    }

    /// The last reliable sequence number acknowledged on this connection.
    #[must_use]
    pub fn acked(&self) -> u64 {
        self.acked
    }

    /// Bytes of input credit available now.
    #[must_use]
    pub fn input_credit(&self) -> u64 {
        self.input_credit.available()
    }

    /// Bytes of output and screens received and not yet consumed.
    #[must_use]
    pub fn output_held(&self) -> u64 {
        self.window.map_or(0, |window| window.held())
    }

    /// Handles one message from the host; `len` is its payload length on the wire. Returns what
    /// the caller has to handle, if anything.
    pub fn receive(
        &mut self,
        message: pb::HostMessage,
        len: u64,
    ) -> Result<Option<FromHost>, LinkError> {
        host::check_host_message(&message)?;
        let seq = message.seq;
        let Some(body) = message.body else { return Err(LinkError::Unexpected("no body")) };
        match (self.phase, body) {
            (Phase::Hello, HostBody::Hello(hello)) => {
                match accept_hello(&hello, &self.identity.supported, host::ACCEPTED_KINDS) {
                    Ok(accepted) => {
                        let ack = hello_ack(
                            &accepted,
                            &self.identity.version,
                            &[],
                            &self.identity.channel,
                            self.identity.instance,
                        );
                        self.out.push_back(daemon_message(DaemonBody::HelloAck(ack)));
                        self.accepted = Some(accepted);
                        self.phase = Phase::Status;
                        Ok(None)
                    }
                    Err(error) => {
                        let refused =
                            refusal(&error, &self.identity.supported, &self.identity.version);
                        self.out.push_back(daemon_message(DaemonBody::Error(refused.into())));
                        Err(LinkError::Refused(error))
                    }
                }
            }
            (Phase::Status, HostBody::Status(status)) => {
                let status = HostStatus::try_from(status)?;
                if let Some(expected) = self.expected
                    && expected != status.kernel_session
                {
                    return Err(LinkError::WrongSession { expected, got: status.kernel_session });
                }
                self.input_order = InputSequence::continuing_after(status.last_input_seq);
                self.status = Some(status);
                self.phase = Phase::Resume;
                Ok(Some(FromHost::Status(status)))
            }
            (Phase::Resume | Phase::Ready, HostBody::Credit(credit)) => {
                self.input_credit.receive(credit.bytes)?;
                Ok(Some(FromHost::InputCredit(self.input_credit.available())))
            }
            (Phase::Ready, HostBody::Screen(screen)) => {
                let window = self.window.as_mut().ok_or(LinkError::Unexpected("screen"))?;
                window.received(len)?;
                self.credit_to_return += window.consumed(len);
                Ok(Some(FromHost::Screen(ScreenUpdate::try_from(screen)?)))
            }
            (Phase::Ready, HostBody::Completions(completions)) if self.completes() => {
                Ok(Some(FromHost::Completions(CompletionReply::try_from(completions)?)))
            }
            (Phase::Ready, HostBody::PathTranslated(answer)) if self.asks_paths() => {
                Ok(Some(FromHost::PathAnswer(PathAnswer::try_from(answer)?)))
            }
            (Phase::Ready, HostBody::LinkResolved(answer)) if self.asks_paths() => {
                Ok(Some(FromHost::LinkAnswer(LinkAnswer::try_from(answer)?)))
            }
            (Phase::Ready, HostBody::ClipboardWrite(write)) if self.takes_clipboard() => {
                // Consumed on receipt and never stored (host.md "Clipboard (1.2)").
                let window = self.window.as_mut().ok_or(LinkError::Unexpected("clipboard"))?;
                window.received(len)?;
                self.credit_to_return += window.consumed(len);
                match ClipboardWrite::try_from(write) {
                    Ok(write) => Ok(Some(FromHost::Clipboard(write))),
                    Err(error) => {
                        // Dropped; it never ends the connection. A host that asked with it
                        // (undecided) may ask again.
                        tracing::debug!(%error, "a malformed clipboard write was dropped");
                        if self.told == Some(ClipboardVerdict::Undecided) {
                            self.tell_clipboard(ClipboardVerdict::Undecided);
                        }
                        Ok(None)
                    }
                }
            }
            (Phase::Ready, HostBody::CropItem(_) | HostBody::CropAssetPart(_))
                if !self.takes_crop() =>
            {
                Err(LinkError::Unexpected("a CROP message below host protocol 1.3"))
            }
            (Phase::Ready, body) if host::is_reliable(&body) => {
                if host::ends_session(&body) {
                    self.ended = Some(seq);
                }
                let uses_credit = host::host_message_uses_credit(&body);
                if uses_credit {
                    let window = self.window.as_mut().ok_or(LinkError::Unexpected("output"))?;
                    window.received(len)?;
                }
                match self.receiver.receive(seq)? {
                    Delivery::Duplicate => {
                        if uses_credit && let Some(window) = self.window.as_mut() {
                            self.credit_to_return += window.consumed(len);
                        }
                        Ok(None)
                    }
                    Delivery::New
                        if matches!(body, HostBody::CropItem(_) | HostBody::CropAssetPart(_)) =>
                    {
                        let receipt = CropReceipt::read(body);
                        let credit = if uses_credit { len } else { 0 };
                        Ok(Some(FromHost::Crop { seq, receipt, credit }))
                    }
                    Delivery::New => {
                        let event = HostEvent::try_from(body)?;
                        let credit = if uses_credit { len } else { 0 };
                        Ok(Some(FromHost::Event { seq, event, credit }))
                    }
                }
            }
            (_, _) => Err(LinkError::Unexpected("a host message out of turn")),
        }
    }

    /// Resumes the connection from what the daemon's store holds: every reliable message up
    /// to `stored` (0: nothing). Sends `ack` and opens the output window of
    /// [`DAEMON_UNFLUSHED_BUDGET`] (spec §6.3, §10.3).
    pub fn resume(&mut self, stored: u64) -> Result<(), LinkError> {
        if self.phase != Phase::Resume {
            return Err(LinkError::Misuse("resume once, right after the status"));
        }
        let status = self.status.ok_or(LinkError::Misuse("no status"))?;
        if stored >= status.next_seq {
            return Err(LinkError::Misuse("the store holds more than the host ever sent"));
        }
        self.receiver = ReliableReceiver::new(stored);
        self.acked = stored;
        self.out.push_back(daemon_message(DaemonBody::Ack(pb::Ack { through_seq: stored })));
        let (window, grant) = Window::open(DAEMON_UNFLUSHED_BUDGET)?;
        self.window = Some(window);
        self.out.push_back(daemon_message(DaemonBody::Credit(pb::Credit { bytes: grant })));
        self.phase = Phase::Ready;
        Ok(())
    }

    /// Whether the connection carries CROP items and assets (host 1.3, `host::supports_crop`).
    #[must_use]
    pub fn takes_crop(&self) -> bool {
        self.negotiated().is_some_and(host::supports_crop)
    }

    /// Whether the host speaks host protocol 1.2 and reports OSC 52 writes
    /// ([`host::supports_clipboard`]).
    #[must_use]
    pub fn takes_clipboard(&self) -> bool {
        self.negotiated().is_some_and(host::supports_clipboard)
    }

    /// Tells the host the daemon's verdict on its OSC 52 writes (`clipboard_decision`, host.md
    /// "Clipboard (1.2)"): once the connection is resumed, which every connection of 1.2 needs
    /// before the host reports a write, and whenever the verdict changes. A host below 1.2 is
    /// told nothing.
    pub fn clipboard_verdict(&mut self, verdict: ClipboardVerdict) -> Result<(), LinkError> {
        if self.phase != Phase::Ready {
            return Err(LinkError::Misuse("the clipboard verdict follows resume"));
        }
        self.tell_clipboard(verdict);
        Ok(())
    }

    /// Sends the host the daemon's verdict on its OSC 52 writes, on a connection of 1.2.
    fn tell_clipboard(&mut self, verdict: ClipboardVerdict) {
        if self.takes_clipboard() {
            let decision = host::clipboard_decision(verdict);
            self.out.push_back(daemon_message(DaemonBody::ClipboardDecision(decision)));
            self.told = Some(verdict);
        }
    }

    /// Everything up to `through_seq` is durable: tell the host (spec §10.2).
    pub fn ack(&mut self, through_seq: u64) -> Result<(), LinkError> {
        if self.phase != Phase::Ready || through_seq > self.receiver.last() {
            return Err(LinkError::Misuse("acknowledge only what was received"));
        }
        self.acked = self.acked.max(through_seq);
        self.out.push_back(daemon_message(DaemonBody::Ack(pb::Ack { through_seq })));
        Ok(())
    }

    /// The lines of `output` messages worth `credit` bytes are written to their chunk files and
    /// out of the daemon's memory: return the credit.
    pub fn consumed(&mut self, credit: u64) {
        if let Some(window) = self.window.as_mut() {
            self.credit_to_return += window.consumed(credit);
        }
    }

    /// Sends a command other than `input` (use [`Link::input`] for that).
    pub fn command(&mut self, command: &HostCommand) -> Result<(), LinkError> {
        if self.phase != Phase::Ready {
            return Err(LinkError::Misuse("commands follow resume"));
        }
        if matches!(command, HostCommand::Input { .. }) {
            return Err(LinkError::Misuse("input goes through Link::input"));
        }
        self.out.push_back(daemon_message(DaemonBody::try_from(command)?));
        Ok(())
    }

    /// Sends an input event for `run` with the next input sequence number, if it fits the
    /// host's window; returns that number. [`LinkError::NoCredit`] leaves the order untouched.
    pub fn input(&mut self, run: RunId, event: InputEvent) -> Result<u64, LinkError> {
        if self.phase != Phase::Ready {
            return Err(LinkError::Misuse("input follows resume"));
        }
        let seq = self.input_order.last() + 1;
        let message =
            daemon_message(DaemonBody::try_from(&HostCommand::Input { run, seq, event })?);
        if !self.input_credit.try_spend(message.encoded_len() as u64) {
            return Err(LinkError::NoCredit);
        }
        self.input_order.assign();
        self.out.push_back(message);
        Ok(seq)
    }

    /// Sends an input event with an explicit sequence number, as a daemon that repeats an event
    /// after a reconnect does (the host drops numbers it has applied). Spends credit like
    /// [`Link::input`] and does not change the order.
    pub fn input_with_seq(
        &mut self,
        run: RunId,
        seq: u64,
        event: InputEvent,
    ) -> Result<(), LinkError> {
        if self.phase != Phase::Ready {
            return Err(LinkError::Misuse("input follows resume"));
        }
        let message =
            daemon_message(DaemonBody::try_from(&HostCommand::Input { run, seq, event })?);
        if !self.input_credit.try_spend(message.encoded_len() as u64) {
            return Err(LinkError::NoCredit);
        }
        self.out.push_back(message);
        Ok(())
    }

    /// Whether the host speaks host protocol 1.1 and takes `complete`
    /// ([`host::supports_completion`]): a 1.0 host never gets one.
    #[must_use]
    pub fn completes(&self) -> bool {
        self.negotiated().is_some_and(host::supports_completion)
    }

    /// Asks the kernel's completion system (host protocol 1.1, spec §4.8). The host answers with
    /// [`FromHost::Completions`] of the same `req`.
    pub fn complete(&mut self, query: &CompletionQuery) -> Result<(), LinkError> {
        if self.phase != Phase::Ready {
            return Err(LinkError::Misuse("complete follows resume"));
        }
        if !self.completes() {
            return Err(LinkError::Misuse("a host of protocol 1.0 does not complete"));
        }
        self.out.push_back(daemon_message(DaemonBody::Complete(query.into())));
        Ok(())
    }

    /// Whether the host speaks host protocol 1.3 and answers path and link questions
    /// ([`host::supports_paths`]).
    #[must_use]
    pub fn asks_paths(&self) -> bool {
        self.negotiated().is_some_and(host::supports_paths)
    }

    /// Asks the host for a path in another environment (host protocol 1.3 `translate_path`,
    /// spec §13.4). The host answers with [`FromHost::PathAnswer`] of the same `req`.
    pub fn translate_path(&mut self, query: &PathQuery) -> Result<(), LinkError> {
        self.ask_path(DaemonBody::TranslatePath(pb::TranslatePath::try_from(query)?))
    }

    /// Asks the host which file a `file:` URI names (host protocol 1.3 `resolve_link`). The host
    /// answers with [`FromHost::LinkAnswer`] of the same `req`.
    pub fn resolve_link(&mut self, query: &LinkQuery) -> Result<(), LinkError> {
        self.ask_path(DaemonBody::ResolveLink(query.into()))
    }

    fn ask_path(&mut self, body: DaemonBody) -> Result<(), LinkError> {
        if self.phase != Phase::Ready {
            return Err(LinkError::Misuse("path questions follow resume"));
        }
        if !self.asks_paths() {
            return Err(LinkError::Misuse("a host below protocol 1.3 answers no path question"));
        }
        self.out.push_back(daemon_message(body));
        Ok(())
    }

    /// The next message to send to the host.
    pub fn poll_message(&mut self) -> Option<pb::DaemonMessage> {
        if let Some(message) = self.out.pop_front() {
            return Some(message);
        }
        if self.credit_to_return > 0 {
            let bytes = std::mem::take(&mut self.credit_to_return);
            return Some(daemon_message(DaemonBody::Credit(pb::Credit { bytes })));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use console_domain::clipboard::ClipboardWrite;
    use console_domain::kernel::TerminalSize;
    use console_protocol::common::handshake::{ClientKind, hello};
    use console_protocol::common::pb as common_pb;

    use super::*;

    /// A link to a host of `version`, resumed, with the daemon's messages so far.
    fn resumed(version: ProtocolVersion) -> (Link, Vec<DaemonBody>) {
        let kernel_session = KernelSessionId::new();
        let mut link = Link::new(DaemonIdentity::new("test", Channel::dev()), Some(kernel_session));
        let hello = hello(ClientKind::Host, "test-host", &[version], &[]);
        let message = |body| pb::HostMessage { seq: 0, body: Some(body) };
        link.receive(message(HostBody::Hello(hello)), 0).unwrap();
        let status = HostStatus {
            kernel_session,
            launched: true,
            next_seq: 1,
            size: TerminalSize::clamped(80, 24),
            run: None,
            last_input_seq: 0,
        };
        link.receive(message(HostBody::Status((&status).into())), 0).unwrap();
        link.resume(0).unwrap();
        let said = std::iter::from_fn(|| link.poll_message()).filter_map(|m| m.body).collect();
        (link, said)
    }

    /// What the link sends next.
    fn sent(link: &mut Link) -> Vec<DaemonBody> {
        std::iter::from_fn(|| link.poll_message()).filter_map(|m| m.body).collect()
    }

    fn verdict(body: &DaemonBody) -> Option<ClipboardVerdict> {
        match body {
            DaemonBody::ClipboardDecision(decision) => Some(host::clipboard_verdict(decision)),
            _ => None,
        }
    }

    /// Host 1.2 (host.md "Clipboard (1.2)"): the host hears the verdict the caller tells it
    /// once the connection is resumed; a write is consumed on receipt and handed to the caller;
    /// a malformed one is dropped, answered undecided when the host asked with it, and never
    /// ends the connection.
    #[test]
    fn a_host_of_1_2_hears_the_verdict_and_its_writes_reach_the_caller() {
        let (mut link, said) = resumed(host::V1_2);
        assert!(
            matches!(
                said[..],
                [DaemonBody::HelloAck(_), DaemonBody::Ack(_), DaemonBody::Credit(_)]
            ),
            "no verdict before the caller's: {said:?}"
        );
        link.clipboard_verdict(ClipboardVerdict::Undecided).unwrap();
        let told: Vec<_> = sent(&mut link).iter().map(verdict).collect();
        assert_eq!(told, [Some(ClipboardVerdict::Undecided)]);
        let write = ClipboardWrite { run: None, clipboard: true, primary: false, text: "x".into() };
        let wire = common_pb::ClipboardWrite::from(&write);
        let message = pb::HostMessage { seq: 0, body: Some(HostBody::ClipboardWrite(wire)) };
        let len = message.encoded_len() as u64;
        assert_eq!(link.receive(message, len), Ok(Some(FromHost::Clipboard(write))));
        let returned = sent(&mut link);
        assert!(
            matches!(returned[..], [DaemonBody::Credit(pb::Credit { bytes })] if bytes == len),
            "consumed on receipt: {returned:?}"
        );
        // A malformed write: dropped, and the host, which asked with it, may ask again.
        let nowhere = common_pb::ClipboardWrite { clipboard: false, ..Default::default() };
        let bad = pb::HostMessage { seq: 0, body: Some(HostBody::ClipboardWrite(nowhere)) };
        assert_eq!(link.receive(bad.clone(), 4), Ok(None));
        assert_eq!(link.output_held(), 0, "consumed on receipt");
        let answered = sent(&mut link);
        assert_eq!(answered.first().and_then(verdict), Some(ClipboardVerdict::Undecided));
        // After an allow the host asks nothing: a malformed write is only dropped.
        link.clipboard_verdict(ClipboardVerdict::Allow).unwrap();
        sent(&mut link);
        assert_eq!(link.receive(bad, 4), Ok(None));
        assert!(sent(&mut link).iter().all(|body| verdict(body).is_none()));
    }

    #[test]
    fn the_verdict_follows_resume() {
        let kernel_session = KernelSessionId::new();
        let mut link = Link::new(DaemonIdentity::new("test", Channel::dev()), Some(kernel_session));
        let early = link.clipboard_verdict(ClipboardVerdict::Allow);
        assert!(matches!(early, Err(LinkError::Misuse(_))), "{early:?}");
    }

    #[test]
    fn a_host_below_1_2_hears_no_verdict_and_may_send_no_write() {
        let (mut link, said) = resumed(host::V1_1);
        assert!(!said.iter().any(|body| matches!(body, DaemonBody::ClipboardDecision(_))));
        link.clipboard_verdict(ClipboardVerdict::Allow).unwrap();
        assert!(sent(&mut link).is_empty(), "nothing for a host of 1.1");
        let message = pb::HostMessage {
            seq: 0,
            body: Some(HostBody::ClipboardWrite(common_pb::ClipboardWrite::default())),
        };
        assert!(matches!(link.receive(message, 2), Err(LinkError::Unexpected(_))));
    }

    /// A CROP item as a host of another build might send it: `kind` and `text` as given.
    fn crop_item(kind: &str, text: &str) -> pb::CropItem {
        use console_protocol::common::WireId as _;
        pb::CropItem {
            id: console_domain::ids::ItemId::new().to_wire(),
            kind: kind.into(),
            schema_version: 1,
            fallback_text: text.into(),
            payload: "{}".into(),
            state: common_pb::ItemState::Ok as i32,
            at_ms: 1,
            ..pb::CropItem::default()
        }
    }

    /// Host.md "Rich output (1.3)": the daemon reads a CROP message again; one it finds invalid
    /// is a drop to acknowledge, in its place in the sequence and never a protocol error, and a
    /// valid one is a message to store. Both take credit. A host below 1.3 may send none.
    #[test]
    fn an_invalid_crop_message_is_acknowledged_and_dropped_never_an_error() {
        let (mut link, _) = resumed(host::V1_3);
        let invalid = pb::HostMessage {
            seq: 1,
            body: Some(HostBody::CropItem(crop_item("Not A Kind", "a\u{7}b"))),
        };
        let len = invalid.encoded_len() as u64;
        match link.receive(invalid, len) {
            Ok(Some(FromHost::Crop { seq: 1, receipt: CropReceipt::Drop(_), credit })) => {
                assert_eq!(credit, len);
            }
            other => panic!("a drop, not {other:?}"),
        }
        let valid = pb::HostMessage {
            seq: 2,
            body: Some(HostBody::CropItem(crop_item("console.text", "fine"))),
        };
        let len = valid.encoded_len() as u64;
        assert!(matches!(
            link.receive(valid, len),
            Ok(Some(FromHost::Crop { seq: 2, receipt: CropReceipt::Store(_), .. }))
        ));
        link.ack(2).unwrap();
        assert!(
            sent(&mut link)
                .iter()
                .any(|body| matches!(body, DaemonBody::Ack(ack) if ack.through_seq == 2))
        );

        let (mut old, _) = resumed(host::V1_2);
        let early = pb::HostMessage {
            seq: 1,
            body: Some(HostBody::CropItem(crop_item("console.text", "fine"))),
        };
        assert!(matches!(old.receive(early, 10), Err(LinkError::Unexpected(_))));
    }
}

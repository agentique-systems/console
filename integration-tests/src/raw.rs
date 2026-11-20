//! A connection below `console_client`: the caller writes whatever bytes and frames it likes
//! and sees exactly what the daemon sends, frame by frame, including the close (spec §7.2,
//! §7.5, §12.2 "IPC").
//!
//! For what a well-behaved client library never does: offering another protocol version,
//! claiming another client kind, never reading, and sending garbage.

use std::io::Write;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use console_platform::ipc::blocking::{self, FrameReader, FrameWriter, Stream};
use console_protocol::client::pb;
use console_protocol::common::handshake::{ClientKind, hello};
use console_protocol::common::{codec, pb as common_pb};
use console_protocol::{Channel, ProtocolVersion};

/// A request: one arm of `ClientMessage.body`.
pub type Request = pb::client_message::Body;
/// An answer: one arm of `ServerMessage.body`.
pub type Reply = pb::server_message::Body;

/// What a raw connection yielded.
// One short-lived value at a time; callers match on the frame in place.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum Received {
    /// One frame from the daemon.
    Frame(pb::ServerMessage),
    /// The daemon closed the connection.
    Closed,
    /// Nothing arrived in time.
    Timeout,
}

/// The wire form of client frames, for writing many of them in one go.
pub fn encode_frames(
    frames: impl IntoIterator<Item = pb::ClientMessage>,
) -> anyhow::Result<Vec<u8>> {
    let mut writer = FrameWriter::new(Vec::new(), codec());
    for frame in frames {
        writer.write(&frame).context("encode a frame")?;
    }
    Ok(writer.get_ref().clone())
}

/// A `daemon_status` request with `request_id` and no operation ID.
#[must_use]
pub fn status_request(request_id: u64) -> pb::ClientMessage {
    pb::ClientMessage {
        request_id,
        operation_id: Vec::new(),
        body: Some(Request::DaemonStatus(pb::DaemonStatus {})),
    }
}

/// A raw connection to the daemon. Dropping it closes the connection.
pub struct RawClient {
    stream: Stream,
    writer: FrameWriter<Stream>,
    /// `Some(frame)` per frame, `None` when the connection ended.
    frames: Option<Receiver<Option<pb::ServerMessage>>>,
    next_request: u64,
}

impl RawClient {
    /// Connects and starts reading. No handshake is done.
    pub fn connect(channel: &Channel) -> anyhow::Result<RawClient> {
        let mut raw = Self::connect_unread(channel)?;
        raw.start_reading()?;
        Ok(raw)
    }

    /// Connects without reading anything the daemon sends: a client that does not keep up.
    pub fn connect_unread(channel: &Channel) -> anyhow::Result<RawClient> {
        let stream = blocking::connect(channel).context("raw connect")?;
        let writer = FrameWriter::new(stream.try_clone()?, codec());
        Ok(RawClient { stream, writer, frames: None, next_request: 1 })
    }

    /// Starts reading what the daemon has sent and sends from now on.
    pub fn start_reading(&mut self) -> anyhow::Result<()> {
        let mut reader = FrameReader::new(self.stream.try_clone()?, codec());
        let (sender, receiver) = mpsc::channel();
        std::thread::Builder::new().name("raw-client-reader".to_owned()).spawn(move || {
            loop {
                // A close inside a frame is a close too.
                let frame = reader.read::<pb::ServerMessage>().ok().flatten();
                let ended = frame.is_none();
                if sender.send(frame).is_err() || ended {
                    break;
                }
            }
        })?;
        self.frames = Some(receiver);
        Ok(())
    }

    /// A second handle to the connection, for writing from another thread.
    pub fn clone_stream(&self) -> anyhow::Result<Stream> {
        self.stream.try_clone().context("clone the raw connection")
    }

    /// Writes arbitrary bytes.
    pub fn write_bytes(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        self.stream.write_all(bytes).context("raw write")
    }

    /// Sends a request with the next request ID and no operation ID, and returns that ID.
    pub fn send(&mut self, body: Request) -> anyhow::Result<u64> {
        let request_id = self.next_request;
        self.next_request += 1;
        let frame = pb::ClientMessage { request_id, operation_id: Vec::new(), body: Some(body) };
        self.writer.write(&frame).context("raw frame write")?;
        Ok(request_id)
    }

    /// Sends a request with the next request ID and `operation_id` (16 bytes for an operation
    /// ID of its own), and returns that request ID.
    pub fn send_with_operation(
        &mut self,
        body: Request,
        operation_id: &[u8],
    ) -> anyhow::Result<u64> {
        let request_id = self.next_request;
        self.next_request += 1;
        let frame =
            pb::ClientMessage { request_id, operation_id: operation_id.to_vec(), body: Some(body) };
        self.writer.write(&frame).context("raw frame write")?;
        Ok(request_id)
    }

    /// The request ID the next [`RawClient::send`] will use.
    #[must_use]
    pub fn next_request_id(&self) -> u64 {
        self.next_request
    }

    /// Sends a `Hello` of `kind` that offers `supported`.
    pub fn send_hello_as(
        &mut self,
        kind: ClientKind,
        supported: &[ProtocolVersion],
    ) -> anyhow::Result<u64> {
        self.send(Request::Hello(hello(kind, "0.0.1-harness", supported, &[])))
    }

    /// Sends a CLI `Hello` that offers `supported`.
    pub fn send_hello(&mut self, supported: &[ProtocolVersion]) -> anyhow::Result<u64> {
        self.send_hello_as(ClientKind::Cli, supported)
    }

    /// Offers `supported` and returns the daemon's acknowledgement.
    pub fn handshake(
        &mut self,
        supported: &[ProtocolVersion],
    ) -> anyhow::Result<common_pb::HelloAck> {
        let request_id = self.send_hello(supported)?;
        match self.reply(request_id, Duration::from_secs(20))? {
            Reply::HelloAck(ack) => Ok(ack),
            other => bail!("expected HelloAck, got {other:?}"),
        }
    }

    /// The next thing the daemon sent, waiting up to `timeout`.
    pub fn recv(&self, timeout: Duration) -> Received {
        let Some(frames) = self.frames.as_ref() else { return Received::Timeout };
        match frames.recv_timeout(timeout) {
            Ok(Some(frame)) => Received::Frame(frame),
            Ok(None) | Err(RecvTimeoutError::Disconnected) => Received::Closed,
            Err(RecvTimeoutError::Timeout) => Received::Timeout,
        }
    }

    /// The next frame, which must be the answer to `request_id`: the daemon sends nothing
    /// else to a client that has not subscribed to anything.
    pub fn reply(&self, request_id: u64, timeout: Duration) -> anyhow::Result<Reply> {
        match self.recv(timeout) {
            Received::Frame(pb::ServerMessage { request_id: id, body: Some(body) })
                if id == request_id =>
            {
                Ok(body)
            }
            other => bail!("expected the answer to request {request_id}, got {other:?}"),
        }
    }

    /// Reads until the daemon closes the connection, and returns the frames that came before
    /// the close. Fails when the connection is still open after `timeout`.
    pub fn frames_until_closed(&self, timeout: Duration) -> anyhow::Result<Vec<pb::ServerMessage>> {
        let deadline = Instant::now() + timeout;
        let mut frames = Vec::new();
        loop {
            match self.recv(deadline.saturating_duration_since(Instant::now())) {
                Received::Frame(frame) => frames.push(frame),
                Received::Closed => return Ok(frames),
                Received::Timeout => {
                    bail!("the daemon did not close the connection within {timeout:?}")
                }
            }
        }
    }
}

impl Drop for RawClient {
    fn drop(&mut self) {
        // Ends the reader thread.
        let _ = self.stream.shutdown();
    }
}

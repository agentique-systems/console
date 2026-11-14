//! A connection below `console_client`: the caller writes whatever bytes and frames it likes
//! and sees exactly what the daemon sends, frame by frame, including the close (spec §6.5).
//!
//! For what a well-behaved client library never does: offering another protocol version,
//! leaving in the middle of a replay, never reading, and sending garbage.

use std::io::Write;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use console_platform::ipc::blocking::{self, FrameReader, FrameWriter, Stream};
use console_protocol::handshake::hello;
use console_protocol::{Channel, FrameCodec, ProtocolVersion, pb};
use pb::client_frame::Body as Request;
use pb::server_frame::Body as Reply;

/// What a raw connection yielded.
// One short-lived value at a time; callers match on the frame in place.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum Received {
    /// One frame from the daemon.
    Frame(pb::ServerFrame),
    /// The daemon closed the connection.
    Closed,
    /// Nothing arrived in time.
    Timeout,
}

/// The wire form of client frames, for writing many of them in one go.
pub fn encode_frames(frames: impl IntoIterator<Item = pb::ClientFrame>) -> anyhow::Result<Vec<u8>> {
    let mut writer = FrameWriter::new(Vec::new(), FrameCodec::new());
    for frame in frames {
        writer.write(&frame).context("encode a frame")?;
    }
    Ok(writer.get_ref().clone())
}

/// A raw connection to the daemon. Dropping it closes the connection.
pub struct RawClient {
    stream: Stream,
    writer: FrameWriter<Stream>,
    /// `Some(frame)` per frame, `None` when the connection ended.
    frames: Option<Receiver<Option<pb::ServerFrame>>>,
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
        let writer = FrameWriter::new(stream.try_clone()?, FrameCodec::new());
        Ok(RawClient { stream, writer, frames: None, next_request: 1 })
    }

    /// Starts reading what the daemon has sent and sends from now on.
    pub fn start_reading(&mut self) -> anyhow::Result<()> {
        let mut reader = FrameReader::new(self.stream.try_clone()?, FrameCodec::new());
        let (sender, receiver) = mpsc::channel();
        std::thread::Builder::new().name("raw-client-reader".to_owned()).spawn(move || {
            loop {
                // A close inside a frame is a close too.
                let frame = reader.read::<pb::ServerFrame>().ok().flatten();
                let ended = frame.is_none();
                if sender.send(frame).is_err() || ended {
                    break;
                }
            }
        })?;
        self.frames = Some(receiver);
        Ok(())
    }

    /// Writes arbitrary bytes.
    pub fn write_bytes(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        self.stream.write_all(bytes).context("raw write")
    }

    /// Sends a request with the next request ID and returns that ID.
    pub fn send(&mut self, body: Request) -> anyhow::Result<u64> {
        let request_id = self.next_request;
        self.next_request += 1;
        let frame = pb::ClientFrame { request_id, operation_id: Vec::new(), body: Some(body) };
        self.writer.write(&frame).context("raw frame write")?;
        Ok(request_id)
    }

    /// The request ID the next [`RawClient::send`] will use.
    #[must_use]
    pub fn next_request_id(&self) -> u64 {
        self.next_request
    }

    /// Sends a `Hello` that offers `supported`.
    pub fn send_hello(&mut self, supported: &[ProtocolVersion]) -> anyhow::Result<u64> {
        let hello = hello(pb::ClientKind::Cli, "0.0.1-harness", supported, &["toy.v1"]);
        self.send(Request::Hello(hello))
    }

    /// Offers `supported` and returns the daemon's acknowledgement.
    pub fn handshake(&mut self, supported: &[ProtocolVersion]) -> anyhow::Result<pb::HelloAck> {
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

    /// The next frame, which must be the reply to `request_id`. An event before the reply is
    /// an error: the daemon sends a subscription's reply before its first event, and a client
    /// that has not subscribed gets no events at all.
    pub fn reply(&self, request_id: u64, timeout: Duration) -> anyhow::Result<Reply> {
        match self.recv(timeout) {
            Received::Frame(pb::ServerFrame { request_id: id, body: Some(body) })
                if id == request_id =>
            {
                Ok(body)
            }
            other => bail!("expected the reply to request {request_id}, got {other:?}"),
        }
    }

    /// The next frame, which must be a toy event.
    pub fn toy_event(&self, timeout: Duration) -> anyhow::Result<pb::ToyEvent> {
        match self.recv(timeout) {
            Received::Frame(pb::ServerFrame {
                request_id: 0,
                body: Some(Reply::ToyEvent(event)),
            }) => Ok(event),
            other => bail!("expected a toy event, got {other:?}"),
        }
    }

    /// Reads until the daemon closes the connection, and returns the frames that came before
    /// the close. Fails when the connection is still open after `timeout`.
    pub fn frames_until_closed(&self, timeout: Duration) -> anyhow::Result<Vec<pb::ServerFrame>> {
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

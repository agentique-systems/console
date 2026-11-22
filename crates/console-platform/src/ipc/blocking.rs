//! The client side of the endpoint for threads instead of tasks (spec §6.5).
//!
//! The GUI (GPUI's executor) and the CLI are not Tokio programs, so nothing in this module's
//! API is a Tokio type. A [`Stream`] is the same authenticated byte stream as
//! [`Connection`](super::Connection); [`FrameReader`] and [`FrameWriter`] are the blocking
//! twins of the async helpers.
//!
//! A typical client clones the stream once: one thread blocks in [`FrameReader::read`] for
//! replies and stream events while another writes requests. On Windows this needs overlapped
//! I/O, because a synchronous pipe handle serialises all I/O on it: a thread blocked in
//! `ReadFile` would block every `WriteFile` until data arrives.

use std::io::{self, Read, Write};

use bytes::{Buf, BytesMut};
use console_protocol::{Channel, FrameCodec};
use prost::Message;

use super::frame::release_large;
use super::{IpcError, is_disconnect, sys, write_error};

/// A blocking, authenticated connection to the daemon (spec §6.5).
///
/// [`Read`] and [`Write`] block the calling thread. Clones made with [`Stream::try_clone`]
/// refer to the same connection and may be used from different threads at the same time: a
/// read blocked on one clone never delays a write on another.
#[derive(Debug)]
pub struct Stream {
    inner: sys::BlockingStream,
}

impl Stream {
    /// A second handle to the same connection, for use on another thread.
    pub fn try_clone(&self) -> io::Result<Stream> {
        Ok(Stream { inner: self.inner.try_clone()? })
    }

    /// Ends the connection for every clone: a read that is blocked on any clone, and every
    /// later read, returns end-of-stream (`Ok(0)`); writes fail with `BrokenPipe`.
    ///
    /// This is how a client stops its reader thread. On Unix the daemon sees end-of-stream
    /// at once; on Windows it sees it when the last clone has been dropped.
    pub fn shutdown(&self) -> io::Result<()> {
        self.inner.shutdown()
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    /// A no-op: bytes are handed to the operating system by `write`.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Connects to the channel's endpoint of the current user, blocking the calling thread.
///
/// Same contract as the async [`connect`](super::connect):
///
/// * [`IpcError::NotRunning`] — no endpoint exists. Returned at once.
/// * [`IpcError::PeerRejected`] — the endpoint is not served by the current user.
/// * [`IpcError::Busy`] — the endpoint exists but accepted nothing for 5 seconds.
pub fn connect(channel: &Channel) -> Result<Stream, IpcError> {
    Ok(Stream { inner: sys::connect_blocking(channel)? })
}

/// Connects to a CROP endpoint by its native name (spec §9.1: the value of
/// `CONSOLE_CROP_ENDPOINT`, [`super::crop_endpoint_name`]), blocking the calling thread: a local
/// named pipe (`\\.\pipe\...`) on Windows, the absolute path of a Unix socket elsewhere. The
/// server is checked as for [`connect`]: it must run as the current user
/// ([`IpcError::PeerRejected`]), so a producer never hands its token to another user's process.
/// [`IpcError::NotRunning`] when nothing listens there; a name of another form (a remote pipe, a
/// relative path) is an [`IpcError::Io`] error of kind `InvalidInput`.
pub fn connect_crop(name: &str) -> Result<Stream, IpcError> {
    Ok(Stream { inner: sys::connect_blocking_named(name)? })
}

/// Size of the buffer that one transport read fills: the size of the pipe's own buffer.
const READ_LEN: usize = 64 * 1024;

/// Reads length-prefixed protobuf frames from a blocking stream (spec §6.5).
///
/// Memory is bounded by the codec's frame limit: an oversized frame is rejected from its
/// header, before any payload is buffered (spec §13.2 "protocol validation").
#[derive(Debug)]
pub struct FrameReader<R: Read> {
    inner: R,
    codec: FrameCodec,
    buf: BytesMut,
    /// Target of every transport read, allocated once. Only the bytes a read returned are
    /// copied into `buf`, so the work per read is proportional to the data that arrived and
    /// not to the size of the frame that is being assembled.
    scratch: Box<[u8]>,
}

impl<R: Read> FrameReader<R> {
    /// Wraps `inner`. Frames are decoded with `codec`, which carries the payload limit.
    pub fn new(inner: R, codec: FrameCodec) -> Self {
        let scratch = vec![0; READ_LEN].into_boxed_slice();
        Self { inner, codec, buf: BytesMut::new(), scratch }
    }

    /// The wrapped stream.
    pub fn get_ref(&self) -> &R {
        &self.inner
    }

    /// Reads the next frame, blocking until it is complete.
    ///
    /// * `Ok(Some(message))` — one complete frame.
    /// * `Ok(None)` — the peer closed the connection at a frame boundary.
    /// * [`IpcError::Closed`] — the peer closed the connection inside a frame.
    /// * [`IpcError::Frame`] — the frame exceeds the codec's limit or is not a valid message.
    ///
    /// Every error is fatal for the connection: the caller must drop it (ADR-107).
    pub fn read<M: Message + Default>(&mut self) -> Result<Option<M>, IpcError> {
        loop {
            let held = self.buf.len();
            if let Some(message) = self.codec.decode::<M>(&mut self.buf)? {
                release_large(&mut self.buf, held);
                return Ok(Some(message));
            }
            let read = loop {
                match self.inner.read(&mut self.scratch) {
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    other => break other,
                }
            };
            let n = match read {
                Ok(n) => n,
                Err(e) if is_disconnect(e.kind()) => 0,
                Err(e) => return Err(IpcError::Io(e)),
            };
            if n == 0 {
                return if self.buf.is_empty() { Ok(None) } else { Err(IpcError::Closed) };
            }
            // The codec has already reserved room for the rest of a frame whose header is
            // known, so this does not reallocate per read.
            self.buf.extend_from_slice(&self.scratch[..n]);
        }
    }
}

/// Writes length-prefixed protobuf frames to a blocking stream (spec §6.5).
#[derive(Debug)]
pub struct FrameWriter<W: Write> {
    inner: W,
    codec: FrameCodec,
    buf: BytesMut,
}

impl<W: Write> FrameWriter<W> {
    /// Wraps `inner`. Frames are encoded with `codec`, which carries the payload limit.
    pub fn new(inner: W, codec: FrameCodec) -> Self {
        Self { inner, codec, buf: BytesMut::new() }
    }

    /// The wrapped stream.
    pub fn get_ref(&self) -> &W {
        &self.inner
    }

    /// Writes one frame and flushes it, blocking until the transport has accepted every byte.
    ///
    /// * [`IpcError::Frame`] — the message exceeds the codec's limit. Nothing was written and
    ///   the connection stays usable.
    /// * [`IpcError::Closed`] — the peer has closed the connection.
    ///
    /// Any other error leaves a torn frame on the stream: the caller must drop the connection.
    pub fn write<M: Message>(&mut self, message: &M) -> Result<(), IpcError> {
        self.buf.clear();
        self.codec.encode(message, &mut self.buf)?;
        let held = self.buf.len();
        while self.buf.has_remaining() {
            match self.inner.write(&self.buf) {
                Ok(0) => return Err(IpcError::Closed),
                Ok(n) => self.buf.advance(n),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(write_error(e)),
            }
        }
        release_large(&mut self.buf, held);
        self.inner.flush().map_err(write_error)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use console_protocol::pb;

    use super::*;

    fn pong(request_id: u64, nonce: u64) -> pb::ServerFrame {
        pb::ServerFrame {
            request_id,
            body: Some(pb::server_frame::Body::Ping(pb::PingResponse { nonce })),
        }
    }

    /// A reader that hands out at most `step` bytes per call.
    struct Trickle {
        data: Cursor<Vec<u8>>,
        step: usize,
    }

    impl Read for Trickle {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = buf.len().min(self.step);
            self.data.read(&mut buf[..n])
        }
    }

    fn wire(frames: &[pb::ServerFrame]) -> Vec<u8> {
        let mut writer = FrameWriter::new(Vec::new(), FrameCodec::new());
        for frame in frames {
            writer.write(frame).unwrap();
        }
        writer.inner
    }

    #[test]
    fn frames_round_trip_when_bytes_trickle_in() {
        let sent: Vec<_> = (1..=40u64).map(|i| pong(i, i * 7)).collect();
        for step in [1, 3, 4, 5, 64, 4096] {
            let data = Cursor::new(wire(&sent));
            let mut reader = FrameReader::new(Trickle { data, step }, FrameCodec::new());
            for frame in &sent {
                assert_eq!(reader.read::<pb::ServerFrame>().unwrap().as_ref(), Some(frame));
            }
            assert_eq!(reader.read::<pb::ServerFrame>().unwrap(), None, "step {step}");
        }
    }

    /// A reader that records the largest buffer it was asked to fill.
    struct Measured {
        data: Cursor<Vec<u8>>,
        step: usize,
        calls: usize,
        largest: usize,
    }

    impl Read for Measured {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.calls += 1;
            self.largest = self.largest.max(buf.len());
            let n = buf.len().min(self.step);
            self.data.read(&mut buf[..n])
        }
    }

    /// Assembling a large frame from many small reads must cost work proportional to the
    /// bytes that arrive: every read is offered the same fixed buffer, however much of the
    /// frame is still missing.
    #[test]
    fn a_large_frame_is_assembled_from_fixed_size_reads() {
        let big = pb::ServerFrame {
            request_id: 3,
            body: Some(pb::server_frame::Body::Error(pb::Error {
                code: 0,
                message: "y".repeat(1024 * 1024),
                ..Default::default()
            })),
        };
        let bytes = wire(&[big.clone(), pong(4, 4)]);
        let source = Measured { data: Cursor::new(bytes), step: 1000, calls: 0, largest: 0 };
        let mut reader = FrameReader::new(source, FrameCodec::new());
        assert_eq!(reader.read::<pb::ServerFrame>().unwrap(), Some(big));
        assert_eq!(reader.read::<pb::ServerFrame>().unwrap(), Some(pong(4, 4)));
        assert_eq!(reader.read::<pb::ServerFrame>().unwrap(), None);
        assert!(reader.get_ref().calls > 1000);
        assert_eq!(reader.get_ref().largest, READ_LEN);
    }

    #[test]
    fn eof_inside_a_frame_is_closed() {
        let mut bytes = wire(&[pong(1, 1)]);
        bytes.pop();
        let mut reader = FrameReader::new(Cursor::new(bytes), FrameCodec::new());
        assert!(matches!(reader.read::<pb::ServerFrame>(), Err(IpcError::Closed)));

        // A lone partial header is inside a frame too.
        let mut reader = FrameReader::new(Cursor::new(vec![0u8, 0]), FrameCodec::new());
        assert!(matches!(reader.read::<pb::ServerFrame>(), Err(IpcError::Closed)));
    }

    #[test]
    fn an_oversized_frame_is_a_frame_error_on_both_sides() {
        let big = pb::ServerFrame {
            request_id: 1,
            body: Some(pb::server_frame::Body::Error(pb::Error {
                code: 0,
                message: "x".repeat(200),
                ..Default::default()
            })),
        };
        let mut writer = FrameWriter::new(Vec::new(), FrameCodec::with_max_frame_len(64));
        assert!(matches!(writer.write(&big), Err(IpcError::Frame(_))));
        assert!(writer.get_ref().is_empty(), "a refused frame must not reach the stream");

        let bytes = wire(&[big]);
        let mut reader = FrameReader::new(Cursor::new(bytes), FrameCodec::with_max_frame_len(64));
        assert!(matches!(reader.read::<pb::ServerFrame>(), Err(IpcError::Frame(_))));
    }
}

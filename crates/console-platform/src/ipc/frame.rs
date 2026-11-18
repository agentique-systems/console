//! Async framed reads and writes over an endpoint (spec §6.5 "Framing and encoding").
//!
//! The wire format lives in `console-protocol`'s sans-I/O [`FrameCodec`]: a 4-byte big-endian
//! payload length, then one protobuf message. These helpers only move bytes between the codec
//! and an [`AsyncRead`] / [`AsyncWrite`] transport.

use bytes::BytesMut;
use console_protocol::FrameCodec;
use console_protocol::frame::HEADER_LEN;
use prost::Message;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::{IpcError, is_disconnect, write_error};

/// Smallest amount of free buffer space offered to one transport read.
pub(super) const READ_CHUNK: usize = 8 * 1024;
/// A buffer that held more than this for one large frame is replaced by a small one once the
/// frame is gone, so a single 4 MiB frame does not pin 4 MiB per connection for its lifetime.
pub(super) const RETAIN_LIMIT: usize = 64 * 1024;

/// Drops the allocation behind `buf` when it `held` more than [`RETAIN_LIMIT`] bytes and
/// what is left fits a small buffer again. The remaining bytes are kept.
pub(super) fn release_large(buf: &mut BytesMut, held: usize) {
    if held > RETAIN_LIMIT && buf.len() <= RETAIN_LIMIT {
        *buf = BytesMut::from(&buf[..]);
    }
}

/// Reads length-prefixed protobuf frames from an async stream (spec §6.5).
///
/// Memory is bounded by the codec's frame limit: an oversized frame is rejected from its
/// header, before any payload is buffered (spec §13.2 "protocol validation").
#[derive(Debug)]
pub struct FrameReader<R> {
    inner: R,
    codec: FrameCodec,
    buf: BytesMut,
}

impl<R> FrameReader<R> {
    /// Wraps `inner`. Frames are decoded with `codec`, which carries the payload limit.
    pub fn new(inner: R, codec: FrameCodec) -> Self {
        Self { inner, codec, buf: BytesMut::new() }
    }

    /// The wrapped stream.
    pub fn get_ref(&self) -> &R {
        &self.inner
    }
}

impl<R: AsyncRead + Unpin> FrameReader<R> {
    /// Reads the next frame.
    ///
    /// * `Ok(Some(message))` — one complete frame.
    /// * `Ok(None)` — the peer closed the connection at a frame boundary.
    /// * [`IpcError::Closed`] — the peer closed the connection inside a frame.
    /// * [`IpcError::Frame`] — the frame exceeds the codec's limit or is not a valid message.
    ///
    /// Every error is fatal for the connection: the stream position is no longer trustworthy,
    /// so the caller must drop it (ADR-107).
    ///
    /// Cancel safe when the wrapped stream's reads are (true for [`Connection`]): bytes that
    /// already arrived stay buffered for the next call.
    ///
    /// [`Connection`]: super::Connection
    pub async fn read<M: Message + Default>(&mut self) -> Result<Option<M>, IpcError> {
        Ok(self.read_counted::<M>().await?.map(|(message, _)| message))
    }

    /// [`read`](Self::read), with the length the frame's payload had on the wire: what credit
    /// counts (spec §6.5, host protocol: "a message counts its encoded length (frame header
    /// excluded)"). Measuring the decoded message instead would count less whenever the
    /// sender included fields this build does not know, and a credit window would shrink until
    /// the connection stalled. Same errors and cancel safety as [`read`](Self::read).
    pub async fn read_counted<M: Message + Default>(
        &mut self,
    ) -> Result<Option<(M, u64)>, IpcError> {
        loop {
            let held = self.buf.len();
            let len =
                self.buf.first_chunk::<HEADER_LEN>().map(|header| u32::from_be_bytes(*header));
            if let Some(message) = self.codec.decode::<M>(&mut self.buf)? {
                release_large(&mut self.buf, held);
                // A frame was decoded, so its header was there.
                return Ok(Some((message, u64::from(len.unwrap_or(0)))));
            }
            // The codec has already reserved room for the rest of a frame whose header is
            // known. Otherwise offer a fixed chunk.
            if self.buf.capacity() - self.buf.len() < READ_CHUNK {
                self.buf.reserve(READ_CHUNK);
            }
            let n = match self.inner.read_buf(&mut self.buf).await {
                Ok(n) => n,
                Err(e) if is_disconnect(e.kind()) => 0,
                Err(e) => return Err(IpcError::Io(e)),
            };
            if n == 0 {
                return if self.buf.is_empty() { Ok(None) } else { Err(IpcError::Closed) };
            }
        }
    }
}

/// Writes length-prefixed protobuf frames to an async stream (spec §6.5).
#[derive(Debug)]
pub struct FrameWriter<W> {
    inner: W,
    codec: FrameCodec,
    buf: BytesMut,
}

impl<W> FrameWriter<W> {
    /// Wraps `inner`. Frames are encoded with `codec`, which carries the payload limit.
    pub fn new(inner: W, codec: FrameCodec) -> Self {
        Self { inner, codec, buf: BytesMut::new() }
    }

    /// The wrapped stream.
    pub fn get_ref(&self) -> &W {
        &self.inner
    }
}

impl<W: AsyncWrite + Unpin> FrameWriter<W> {
    /// Writes one frame and flushes it. Returns when the transport has accepted every byte,
    /// which is what gives a slow peer backpressure (spec §6.4).
    ///
    /// * [`IpcError::Frame`] — the message exceeds the codec's limit. Nothing was written and
    ///   the connection stays usable.
    /// * [`IpcError::Closed`] — the peer has closed the connection.
    ///
    /// If the returned future is dropped before it completes, the unwritten rest of the frame
    /// stays queued and is sent ahead of the next frame, so the stream never carries a torn
    /// frame followed by a new one.
    pub async fn write<M: Message>(&mut self, message: &M) -> Result<(), IpcError> {
        self.codec.encode(message, &mut self.buf)?;
        let held = self.buf.len();
        self.inner.write_all_buf(&mut self.buf).await.map_err(write_error)?;
        release_large(&mut self.buf, held);
        self.inner.flush().await.map_err(write_error)
    }
}

#[cfg(test)]
mod tests {
    use console_protocol::pb;
    use tokio::io::AsyncWriteExt;

    use super::*;

    fn ping(request_id: u64, nonce: u64) -> pb::ClientFrame {
        pb::ClientFrame {
            request_id,
            operation_id: Vec::new(),
            body: Some(pb::client_frame::Body::Ping(pb::PingRequest { nonce })),
        }
    }

    #[tokio::test]
    async fn frames_round_trip_through_a_tiny_pipe() {
        // A 7-byte pipe splits every frame across several reads and writes.
        let (a, b) = tokio::io::duplex(7);
        let mut writer = FrameWriter::new(a, FrameCodec::new());
        let mut reader = FrameReader::new(b, FrameCodec::new());
        let send = tokio::spawn(async move {
            for i in 1..=50u64 {
                writer.write(&ping(i, i * 3)).await.unwrap();
            }
        });
        for i in 1..=50u64 {
            assert_eq!(reader.read::<pb::ClientFrame>().await.unwrap(), Some(ping(i, i * 3)));
        }
        send.await.unwrap();
        assert_eq!(reader.read::<pb::ClientFrame>().await.unwrap(), None);
    }

    /// Credit counts what was on the wire, also for fields this build does not know.
    #[tokio::test]
    async fn read_counted_reports_the_payload_length_on_the_wire() {
        let (mut a, b) = tokio::io::duplex(1024);
        let mut payload = Vec::new();
        ping(3, 4).encode(&mut payload).unwrap();
        // An unknown field 99 (varint 5): tag 0x98 0x06, value 0x05.
        payload.extend_from_slice(&[0x98, 0x06, 0x05]);
        a.write_all(&(payload.len() as u32).to_be_bytes()).await.unwrap();
        a.write_all(&payload).await.unwrap();
        let mut writer = FrameWriter::new(a, FrameCodec::new());
        writer.write(&ping(5, 6)).await.unwrap();
        let mut reader = FrameReader::new(b, FrameCodec::new());
        let (first, len) = reader.read_counted::<pb::ClientFrame>().await.unwrap().unwrap();
        assert_eq!(first, ping(3, 4));
        assert_eq!(len, payload.len() as u64);
        assert!(len > first.encoded_len() as u64);
        let (second, len) = reader.read_counted::<pb::ClientFrame>().await.unwrap().unwrap();
        assert_eq!((second.clone(), len), (ping(5, 6), second.encoded_len() as u64));
    }

    #[tokio::test]
    async fn eof_inside_a_frame_is_closed_and_at_a_boundary_is_none() {
        let (mut a, b) = tokio::io::duplex(64);
        let mut reader = FrameReader::new(b, FrameCodec::new());
        // Header announcing 10 bytes, then only 3 of them.
        a.write_all(&[0, 0, 0, 10, 1, 2, 3]).await.unwrap();
        drop(a);
        assert!(matches!(reader.read::<pb::ClientFrame>().await, Err(IpcError::Closed)));

        let (a, b) = tokio::io::duplex(64);
        let mut reader = FrameReader::new(b, FrameCodec::new());
        drop(a);
        assert!(matches!(reader.read::<pb::ClientFrame>().await, Ok(None)));
    }

    #[tokio::test]
    async fn an_oversized_message_is_refused_and_the_writer_stays_usable() {
        let (a, b) = tokio::io::duplex(1024);
        let mut writer = FrameWriter::new(a, FrameCodec::with_max_frame_len(32));
        let mut reader = FrameReader::new(b, FrameCodec::new());
        let big = pb::ClientFrame { request_id: 1, operation_id: vec![7; 64], body: None };
        assert!(matches!(writer.write(&big).await, Err(IpcError::Frame(_))));
        writer.write(&ping(2, 2)).await.unwrap();
        assert_eq!(reader.read::<pb::ClientFrame>().await.unwrap(), Some(ping(2, 2)));
    }

    #[tokio::test]
    async fn a_large_frame_does_not_stay_buffered() {
        let (a, b) = tokio::io::duplex(4096);
        let mut writer = FrameWriter::new(a, FrameCodec::new());
        let mut reader = FrameReader::new(b, FrameCodec::new());
        let big =
            pb::ClientFrame { request_id: 1, operation_id: vec![7; 4 * RETAIN_LIMIT], body: None };
        let expected = big.clone();
        let send = tokio::spawn(async move {
            writer.write(&big).await.unwrap();
            writer
        });
        assert_eq!(reader.read::<pb::ClientFrame>().await.unwrap(), Some(expected));
        let writer = send.await.unwrap();
        assert_eq!(reader.buf.capacity(), 0);
        assert_eq!(writer.buf.capacity(), 0);
    }

    #[tokio::test]
    async fn writing_to_a_closed_peer_is_closed() {
        let (a, b) = tokio::io::duplex(16);
        drop(b);
        let mut writer = FrameWriter::new(a, FrameCodec::new());
        assert!(matches!(writer.write(&ping(1, 1)).await, Err(IpcError::Closed)));
    }
}

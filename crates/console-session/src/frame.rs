//! Reading host-protocol frames with their lengths (spec §6.5 "a message counts its encoded
//! length (frame header excluded)").
//!
//! Credit is counted in the bytes a frame's payload had **on the wire**: a receiver that
//! re-encoded the message to measure it would count less than its sender spent whenever the
//! sender included fields this build does not know (a newer minor version), and the window
//! would shrink until the connection stalled. [`FrameReader`] therefore returns the payload
//! length with every message.
//!
//! Writing needs nothing extra: a sender spends `message.encoded_len()`, which is the payload
//! [`console_platform::ipc::FrameWriter`] writes.

use bytes::{Buf, BytesMut};
use console_platform::ipc::IpcError;
use console_protocol::FrameError;
use console_protocol::common::MAX_FRAME_LEN;
use console_protocol::frame::HEADER_LEN;
use prost::Message;
use tokio::io::{AsyncRead, AsyncReadExt};

/// Smallest free buffer space offered to one transport read.
const READ_CHUNK: usize = 8 * 1024;

/// Reads length-prefixed protobuf frames of at most [`MAX_FRAME_LEN`] bytes, with their payload
/// lengths. Cancel safe: bytes that arrived stay buffered for the next call.
#[derive(Debug)]
pub struct FrameReader<R> {
    inner: R,
    buf: BytesMut,
}

impl<R: AsyncRead + Unpin> FrameReader<R> {
    /// Wraps `inner`.
    pub fn new(inner: R) -> Self {
        Self { inner, buf: BytesMut::new() }
    }

    /// The next message and its payload length; `None` when the peer closed the connection at
    /// a frame boundary. Every error is fatal for the connection.
    pub async fn read<M: Message + Default>(&mut self) -> Result<Option<(M, u64)>, IpcError> {
        loop {
            if let Some(header) = self.buf.first_chunk::<HEADER_LEN>() {
                let len = u32::from_be_bytes(*header) as usize;
                if len > MAX_FRAME_LEN {
                    return Err(FrameError::TooLarge { len, max: MAX_FRAME_LEN }.into());
                }
                if self.buf.len() >= HEADER_LEN + len {
                    self.buf.advance(HEADER_LEN);
                    let payload = self.buf.split_to(len);
                    let message = M::decode(payload).map_err(FrameError::from)?;
                    if self.buf.is_empty() && self.buf.capacity() > 2 * MAX_FRAME_LEN {
                        self.buf = BytesMut::new();
                    }
                    return Ok(Some((message, len as u64)));
                }
                self.buf.reserve(HEADER_LEN + len - self.buf.len());
            } else if self.buf.capacity() - self.buf.len() < READ_CHUNK {
                self.buf.reserve(READ_CHUNK);
            }
            let read = match self.inner.read_buf(&mut self.buf).await {
                Ok(read) => read,
                Err(error) if is_disconnect(error.kind()) => 0,
                Err(error) => return Err(IpcError::Io(error)),
            };
            if read == 0 {
                return if self.buf.is_empty() { Ok(None) } else { Err(IpcError::Closed) };
            }
        }
    }
}

/// Whether a read error means that the peer is gone (a broken pipe, a reset socket).
fn is_disconnect(kind: std::io::ErrorKind) -> bool {
    matches!(
        kind,
        std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::NotConnected
    )
}

#[cfg(test)]
mod tests {
    use console_platform::ipc::FrameWriter;
    use console_protocol::common::codec;
    use console_protocol::host::pb;

    use super::*;

    fn credit(bytes: u64) -> pb::HostMessage {
        pb::HostMessage { seq: 0, body: Some(pb::host_message::Body::Credit(pb::Credit { bytes })) }
    }

    #[tokio::test]
    async fn frames_arrive_with_their_payload_lengths_across_tiny_reads() {
        let (a, b) = tokio::io::duplex(3);
        let mut writer = FrameWriter::new(a, codec());
        let mut reader = FrameReader::new(b);
        let sent: Vec<pb::HostMessage> = (0..50).map(|i| credit(i * 977)).collect();
        let expected = sent.clone();
        let send = tokio::spawn(async move {
            for message in &sent {
                writer.write(message).await.unwrap();
            }
        });
        for message in expected {
            let (got, len) = reader.read::<pb::HostMessage>().await.unwrap().unwrap();
            assert_eq!(len, message.encoded_len() as u64);
            assert_eq!(got, message);
        }
        send.await.unwrap();
        assert!(reader.read::<pb::HostMessage>().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn the_wire_length_counts_fields_this_build_does_not_know() {
        use tokio::io::AsyncWriteExt;
        let (mut a, b) = tokio::io::duplex(1024);
        // A credit message followed by an unknown field 99 (varint 5): 2 + 3 bytes.
        let mut payload = Vec::new();
        credit(1).encode(&mut payload).unwrap();
        payload.extend_from_slice(&[0x98, 0x06, 0x05]);
        let mut frame = (payload.len() as u32).to_be_bytes().to_vec();
        frame.extend_from_slice(&payload);
        a.write_all(&frame).await.unwrap();
        let mut reader = FrameReader::new(b);
        let (got, len) = reader.read::<pb::HostMessage>().await.unwrap().unwrap();
        assert_eq!(got, credit(1));
        assert_eq!(len, payload.len() as u64);
        assert!(len > got.encoded_len() as u64);
    }

    #[tokio::test]
    async fn an_oversized_or_torn_frame_is_an_error() {
        use tokio::io::AsyncWriteExt;
        let (mut a, b) = tokio::io::duplex(64);
        a.write_all(&((MAX_FRAME_LEN as u32) + 1).to_be_bytes()).await.unwrap();
        let mut reader = FrameReader::new(b);
        assert!(matches!(
            reader.read::<pb::HostMessage>().await,
            Err(IpcError::Frame(FrameError::TooLarge { .. }))
        ));
        let (mut a, b) = tokio::io::duplex(64);
        a.write_all(&[0, 0, 0, 9, 1]).await.unwrap();
        drop(a);
        let mut reader = FrameReader::new(b);
        assert!(matches!(reader.read::<pb::HostMessage>().await, Err(IpcError::Closed)));
    }
}

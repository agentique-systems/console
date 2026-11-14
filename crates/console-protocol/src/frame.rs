//! Length-prefixed framing (spec §6.5 "Framing and encoding").
//!
//! A frame is a 4-byte big-endian payload length followed by one protobuf message. The
//! codec is sans-I/O: callers feed it bytes read from the endpoint and write out the bytes
//! it produces, so the same code serves Tokio, GPUI's executor, and blocking clients.

use bytes::{Buf, BufMut, BytesMut};
use prost::Message;

/// Size of the length prefix in bytes.
pub const HEADER_LEN: usize = 4;

/// Default upper bound for one frame's payload: 4 MiB *(tunable)*.
///
/// The bound keeps a misbehaving or hostile peer from making the receiver allocate without
/// limit (spec §13.2 "protocol validation"). Larger content (block ranges, assets) is
/// chunked by the messages that carry it.
pub const DEFAULT_MAX_FRAME_LEN: usize = 4 * 1024 * 1024;

/// Target upper bound for one *stream* frame (`DocumentDelta`, a `BlockRowsResponse` page):
/// 64 KiB *(tunable)*.
///
/// A sender splits larger content into several frames. One large frame blocks every frame
/// queued behind it on the connection, including input echo: measured cost is about
/// 3 ms to encode and 4.5 ms to decode per MiB (WP M0-08), several times the M-03 budget of
/// 1 ms for the daemon hop (spec §2.4). The codec does not enforce this bound; producers do.
pub const STREAM_FRAME_TARGET_LEN: usize = 64 * 1024;

/// A framing failure. Every variant is fatal for the connection: the stream position is
/// no longer trustworthy, so the caller must close it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FrameError {
    /// The frame's declared or encoded length exceeds the codec's limit.
    #[error("frame of {len} bytes exceeds the limit of {max} bytes")]
    TooLarge {
        /// Payload length in bytes.
        len: usize,
        /// Configured maximum.
        max: usize,
    },
    /// The payload was not a valid protobuf message of the expected type.
    #[error("frame payload is not a valid message: {0}")]
    Decode(#[from] prost::DecodeError),
    /// The message could not be encoded into the buffer.
    #[error("frame could not be encoded: {0}")]
    Encode(#[from] prost::EncodeError),
}

/// Encodes and decodes length-prefixed protobuf frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameCodec {
    max_frame_len: usize,
}

impl Default for FrameCodec {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameCodec {
    /// A codec with [`DEFAULT_MAX_FRAME_LEN`].
    #[must_use]
    pub const fn new() -> Self {
        Self { max_frame_len: DEFAULT_MAX_FRAME_LEN }
    }

    /// A codec with a custom payload limit. The limit is capped at `u32::MAX`, the largest
    /// length the header can carry.
    #[must_use]
    pub const fn with_max_frame_len(max_frame_len: usize) -> Self {
        let cap = u32::MAX as usize;
        Self { max_frame_len: if max_frame_len > cap { cap } else { max_frame_len } }
    }

    /// The payload limit in bytes.
    #[must_use]
    pub const fn max_frame_len(&self) -> usize {
        self.max_frame_len
    }

    /// Appends one frame carrying `message` to `dst`. On error nothing is appended.
    pub fn encode<M: Message>(&self, message: &M, dst: &mut BytesMut) -> Result<(), FrameError> {
        let len = message.encoded_len();
        if len > self.max_frame_len {
            return Err(FrameError::TooLarge { len, max: self.max_frame_len });
        }
        dst.reserve(HEADER_LEN + len);
        let start = dst.len();
        // `len <= max_frame_len <= u32::MAX`, so the cast is lossless.
        dst.put_u32(len as u32);
        if let Err(e) = message.encode(dst) {
            dst.truncate(start);
            return Err(e.into());
        }
        Ok(())
    }

    /// Removes and decodes the next complete frame from `src`.
    ///
    /// Returns `Ok(None)` when `src` does not yet hold a complete frame; the caller reads
    /// more bytes and calls again. An oversized frame is rejected from its header alone,
    /// before any payload is buffered.
    pub fn decode<M: Message + Default>(
        &self,
        src: &mut BytesMut,
    ) -> Result<Option<M>, FrameError> {
        let Some(header) = src.first_chunk::<HEADER_LEN>() else {
            return Ok(None);
        };
        let len = u32::from_be_bytes(*header) as usize;
        if len > self.max_frame_len {
            return Err(FrameError::TooLarge { len, max: self.max_frame_len });
        }
        if src.len() < HEADER_LEN + len {
            // Reserve only up to the validated frame size.
            src.reserve(HEADER_LEN + len - src.len());
            return Ok(None);
        }
        src.advance(HEADER_LEN);
        let payload = src.split_to(len);
        Ok(Some(M::decode(payload)?))
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::pb;

    fn ping(request_id: u64, nonce: u64) -> pb::ClientFrame {
        pb::ClientFrame {
            request_id,
            operation_id: Vec::new(),
            body: Some(pb::client_frame::Body::Ping(pb::PingRequest { nonce })),
        }
    }

    #[test]
    fn round_trips_one_frame() {
        let codec = FrameCodec::new();
        let mut buf = BytesMut::new();
        codec.encode(&ping(7, 42), &mut buf).unwrap();
        assert_eq!(codec.decode::<pb::ClientFrame>(&mut buf), Ok(Some(ping(7, 42))));
        assert!(buf.is_empty());
        assert_eq!(codec.decode::<pb::ClientFrame>(&mut buf), Ok(None));
    }

    #[test]
    fn header_is_big_endian_payload_length() {
        let codec = FrameCodec::new();
        let msg = ping(1, 2);
        let mut buf = BytesMut::new();
        codec.encode(&msg, &mut buf).unwrap();
        let len = msg.encoded_len();
        assert_eq!(&buf[..HEADER_LEN], (len as u32).to_be_bytes());
        assert_eq!(buf.len(), HEADER_LEN + len);
    }

    #[test]
    fn incomplete_frames_wait_for_more_bytes() {
        let codec = FrameCodec::new();
        let mut full = BytesMut::new();
        codec.encode(&ping(9, 9), &mut full).unwrap();
        let mut buf = BytesMut::new();
        for (i, byte) in full.iter().enumerate() {
            assert_eq!(codec.decode::<pb::ClientFrame>(&mut buf), Ok(None), "at byte {i}");
            buf.put_u8(*byte);
        }
        assert_eq!(codec.decode::<pb::ClientFrame>(&mut buf), Ok(Some(ping(9, 9))));
    }

    #[test]
    fn an_empty_message_is_a_valid_zero_length_frame() {
        let codec = FrameCodec::new();
        let mut buf = BytesMut::new();
        codec.encode(&pb::ClientFrame::default(), &mut buf).unwrap();
        assert_eq!(&buf[..], [0, 0, 0, 0]);
        assert_eq!(codec.decode(&mut buf), Ok(Some(pb::ClientFrame::default())));
    }

    #[test]
    fn oversized_frame_is_rejected_from_the_header_alone() {
        let codec = FrameCodec::with_max_frame_len(16);
        // Only a header claiming 17 bytes; no payload has arrived.
        let mut buf = BytesMut::from(&17u32.to_be_bytes()[..]);
        assert_eq!(
            codec.decode::<pb::ClientFrame>(&mut buf),
            Err(FrameError::TooLarge { len: 17, max: 16 })
        );
    }

    #[test]
    fn a_hostile_length_does_not_cause_a_large_allocation() {
        let codec = FrameCodec::new();
        let mut buf = BytesMut::from(&u32::MAX.to_be_bytes()[..]);
        assert!(matches!(
            codec.decode::<pb::ClientFrame>(&mut buf),
            Err(FrameError::TooLarge { .. })
        ));
        assert!(buf.capacity() < DEFAULT_MAX_FRAME_LEN);
    }

    #[test]
    fn encode_refuses_oversized_messages_and_leaves_the_buffer_untouched() {
        let codec = FrameCodec::with_max_frame_len(8);
        let msg = pb::ClientFrame { request_id: 1, operation_id: vec![0xAB; 64], body: None };
        let mut buf = BytesMut::from(&b"keep"[..]);
        assert!(matches!(codec.encode(&msg, &mut buf), Err(FrameError::TooLarge { max: 8, .. })));
        assert_eq!(&buf[..], b"keep");
    }

    #[test]
    fn garbage_payload_is_a_decode_error() {
        let codec = FrameCodec::new();
        // Length 2, then a field header announcing a length-delimited field that is cut off.
        let mut buf = BytesMut::from(&[0, 0, 0, 2, 0x12, 0x7F][..]);
        assert!(matches!(codec.decode::<pb::ClientFrame>(&mut buf), Err(FrameError::Decode(_))));
    }

    #[test]
    fn max_frame_len_is_capped_at_what_the_header_can_carry() {
        assert_eq!(FrameCodec::with_max_frame_len(usize::MAX).max_frame_len(), u32::MAX as usize);
    }

    proptest! {
        /// Spec §6.5: the endpoint is an ordered byte stream, so frames may arrive split at
        /// any byte boundary. Decoding must return exactly the frames sent, in order.
        #[test]
        fn frames_survive_arbitrary_stream_splits(
            frames in proptest::collection::vec((1u64.., any::<u64>()), 1..12),
            cuts in proptest::collection::vec(1usize..64, 1..32),
        ) {
            let codec = FrameCodec::new();
            let sent: Vec<pb::ClientFrame> = frames.iter().map(|&(id, n)| ping(id, n)).collect();
            let mut wire = BytesMut::new();
            for frame in &sent {
                codec.encode(frame, &mut wire).unwrap();
            }

            let mut received = Vec::new();
            let mut buf = BytesMut::new();
            let mut cuts = cuts.into_iter().cycle();
            while !wire.is_empty() {
                let n = cuts.next().unwrap().min(wire.len());
                buf.extend_from_slice(&wire.split_to(n));
                while let Some(frame) = codec.decode::<pb::ClientFrame>(&mut buf).unwrap() {
                    received.push(frame);
                }
            }
            prop_assert!(buf.is_empty());
            prop_assert_eq!(received, sent);
        }
    }
}

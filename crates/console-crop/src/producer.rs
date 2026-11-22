//! A producer's side of a connection to a CROP endpoint ([`crate::wire`]), over any blocking
//! byte stream: `console show` (spec §9.2) and the tests. Connecting is the caller's
//! (`console_platform::ipc::blocking::connect_crop`).

use std::io::{self, Read, Write};

use crate::wire::{
    Answer, AssetDeclaration, FrameKind, HEADER_LEN, Header, MAX_ANSWER_BYTES, MAX_DATA_BYTES,
    Request, frame, token_line,
};

/// Why a submission did not go through.
#[derive(Debug, thiserror::Error)]
pub enum ProducerError {
    /// The connection failed.
    #[error("the CROP endpoint could not be reached: {0}")]
    Io(#[from] io::Error),
    /// The endpoint closed the connection without an answer: it did not accept the token.
    #[error("the CROP endpoint did not accept the connection")]
    Refused,
    /// The endpoint has no room for another connection now.
    #[error("the CROP endpoint is busy")]
    Busy,
    /// The session takes no CROP now.
    #[error("the session takes no rich output now")]
    Unavailable,
    /// The endpoint ended the connection for a broken rule.
    #[error("the CROP endpoint failed the submission: {0}")]
    Failed(String),
    /// The endpoint answered something this protocol does not define here.
    #[error("the CROP endpoint answered out of turn")]
    Protocol,
}

/// The endpoint took an item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Taken {
    /// The ID it got.
    pub id: String,
    /// Why it became an error item, if it did.
    pub error: Option<String>,
}

/// A connection whose token the endpoint accepted.
#[derive(Debug)]
pub struct Producer<S: Read + Write> {
    stream: S,
}

impl<S: Read + Write> Producer<S> {
    /// Presents `token` (the value of [`crate::TOKEN_VARIABLE`]) over `stream`
    /// ([`crate::wire::token_line`]) and waits until the endpoint accepts it. A connection that
    /// ends first was refused; one the endpoint has no room for is answered busy, possibly before
    /// the token line is written whole, so that answer is read even when writing failed.
    pub fn start(stream: S, token: &str) -> Result<Producer<S>, ProducerError> {
        let mut producer = Producer { stream };
        // A failed write is not the answer yet: an endpoint without room answers busy and closes.
        let _ =
            producer.stream.write_all(&token_line(token)).and_then(|()| producer.stream.flush());
        match producer.answer() {
            Ok(Answer::Ready) => Ok(producer),
            Ok(other) => Err(refusal(other)),
            Err(ProducerError::Io(_)) => Err(ProducerError::Refused),
            Err(error) => Err(error),
        }
    }

    /// Uploads an asset of `declaration.size` bytes read from `data`, in parts.
    pub fn asset(
        &mut self,
        declaration: &AssetDeclaration,
        data: &mut dyn Read,
    ) -> Result<(), ProducerError> {
        self.send(FrameKind::Json, &Request::Asset(declaration.clone()).to_json())?;
        let mut left = declaration.size;
        let mut part = vec![0u8; MAX_DATA_BYTES];
        while left > 0 {
            let want = usize::try_from(left).unwrap_or(usize::MAX).min(MAX_DATA_BYTES);
            data.read_exact(&mut part[..want])?;
            self.send(FrameKind::Data, &part[..want])?;
            left -= want as u64;
        }
        match self.answer()? {
            Answer::Asset { name } if name == declaration.name => Ok(()),
            other => Err(refusal(other)),
        }
    }

    /// Submits an item message (JSON, [`crate::message::ItemMessage::to_json`]).
    pub fn item(&mut self, message: &[u8]) -> Result<Taken, ProducerError> {
        self.send(FrameKind::Json, message)?;
        match self.answer()? {
            Answer::Item { id, error } => Ok(Taken { id, error }),
            other => Err(refusal(other)),
        }
    }

    /// The stream, to close or inspect.
    pub fn into_inner(self) -> S {
        self.stream
    }

    fn send(&mut self, kind: FrameKind, payload: &[u8]) -> Result<(), ProducerError> {
        self.stream.write_all(&frame(kind, payload))?;
        self.stream.flush()?;
        Ok(())
    }

    fn answer(&mut self) -> Result<Answer, ProducerError> {
        let mut header = [0u8; HEADER_LEN];
        self.stream.read_exact(&mut header)?;
        let header = Header::parse(header).map_err(|_| ProducerError::Protocol)?;
        if header.kind != FrameKind::Json || header.payload_len() > MAX_ANSWER_BYTES {
            return Err(ProducerError::Protocol);
        }
        let mut payload = vec![0u8; header.payload_len()];
        self.stream.read_exact(&mut payload)?;
        Answer::parse(&payload).map_err(|_| ProducerError::Protocol)
    }
}

fn refusal(answer: Answer) -> ProducerError {
    match answer {
        Answer::Unavailable => ProducerError::Unavailable,
        Answer::Busy => ProducerError::Busy,
        Answer::Failed { reason } => ProducerError::Failed(reason),
        _ => ProducerError::Protocol,
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    /// A stream whose reads come from canned answers and whose writes are kept.
    struct Canned {
        answers: Cursor<Vec<u8>>,
        written: Vec<u8>,
    }

    impl Read for Canned {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.answers.read(buf)
        }
    }

    impl Write for Canned {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.written.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn canned(answers: &[Answer]) -> Canned {
        let mut bytes = Vec::new();
        for answer in answers {
            bytes.extend_from_slice(&frame(FrameKind::Json, &answer.to_json()));
        }
        Canned { answers: Cursor::new(bytes), written: Vec::new() }
    }

    #[test]
    fn a_producer_presents_its_token_uploads_in_parts_and_submits() {
        let declaration =
            AssetDeclaration { name: "a".into(), media_type: "image/png".into(), size: 1_000_000 };
        let stream = canned(&[
            Answer::Ready,
            Answer::Asset { name: "a".into() },
            Answer::Item { id: "i".into(), error: None },
        ]);
        let mut producer = Producer::start(stream, "tok").unwrap();
        producer.asset(&declaration, &mut &vec![7u8; 1_000_000][..]).unwrap();
        let taken = producer.item(b"{}").unwrap();
        assert_eq!(taken, Taken { id: "i".into(), error: None });
        let written = producer.into_inner().written;
        // The token line, then the declaration, two data frames (768 KiB and the rest), item.
        assert!(written.starts_with(b"tok\n"));
        let mut at = 4;
        let mut kinds = Vec::new();
        while at < written.len() {
            let mut header = [0u8; HEADER_LEN];
            header.copy_from_slice(&written[at..at + HEADER_LEN]);
            let header = Header::parse(header).unwrap();
            kinds.push((header.kind, header.len));
            at += HEADER_LEN + header.payload_len();
        }
        let data: Vec<u32> = kinds
            .iter()
            .filter(|(kind, _)| *kind == FrameKind::Data)
            .map(|(_, len)| *len)
            .collect();
        assert_eq!(data, [768 * 1024, 1_000_000 - 768 * 1024]);
        assert_eq!(kinds.len(), 4);
    }

    #[test]
    fn refusals_are_errors() {
        // The endpoint closes a connection whose token it refuses, without an answer.
        assert!(matches!(Producer::start(canned(&[]), "t"), Err(ProducerError::Refused)));
        assert!(matches!(Producer::start(canned(&[Answer::Busy]), "t"), Err(ProducerError::Busy)));
        let mut producer =
            Producer::start(canned(&[Answer::Ready, Answer::Unavailable]), "t").unwrap();
        assert!(matches!(producer.item(b"{}"), Err(ProducerError::Unavailable)));
    }
}

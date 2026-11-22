//! The CROP endpoint's framing and messages (spec §9.1; ADR-115).
//!
//! A connection to a kernel session's endpoint begins with the **token line**: the session's
//! token as the environment holds it, then a line feed, at most [`MAX_TOKEN_LINE_BYTES`]
//! ([`token_line`]). The endpoint compares the token in constant time; a wrong one (or none
//! within the idle timeout) closes the connection without an answer, after a pause that bounds
//! how fast tokens can be tried. Inside a WSL2 distribution the agent's socket takes the same
//! line and relays what follows it to the session host (ADR-115 item 5), so a producer speaks
//! the same way to both.
//!
//! After the token line the connection carries frames both ways: a kind byte, the payload's
//! length as four little-endian bytes, the payload. Two kinds exist:
//!
//! * [`FrameKind::Json`]: one JSON message of at most [`MAX_JSON_BYTES`] (spec §9.1 "Messages are
//!   JSON, at most 1 MB"); every answer of the endpoint is one, of at most [`MAX_ANSWER_BYTES`].
//! * [`FrameKind::Data`]: 1 byte to [`MAX_DATA_BYTES`] of an asset being uploaded.
//!
//! Once the token is accepted the endpoint answers [`Answer::Ready`]. Then, any number of times
//! and in any order:
//!
//! * an asset ([`Request::Asset`]): its name (the producer's, for its items on this connection),
//!   media type, and size, followed by data frames that add up to the size exactly; answered
//!   [`Answer::Asset`] once the last part is taken;
//! * an item ([`Request::Item`], [`crate::message::ItemMessage`]), which may name the assets
//!   uploaded before it on the same connection; answered [`Answer::Item`] with the ID it got and,
//!   when it became an error item, why.
//!
//! [`Answer::Unavailable`] means the session takes no CROP now (its daemon is of an earlier
//! version, or the session ended): the submission was dropped and the producer shows its
//! fallback text itself. [`Answer::Busy`] means the endpoint has no room for another connection
//! now (it may come instead of [`Answer::Ready`], even before the token line was read): the
//! connection ends, and the producer may try again later. [`Answer::Failed`] ends the connection
//! for a broken rule of this protocol.

use console_domain::item::{sanitize_fallback_text, valid_kind, valid_media_type};
use console_domain::limits::{MAX_ASSET_BYTES, MAX_ASSET_PART_BYTES, MAX_CROP_MESSAGE_BYTES};
use serde_json::{Map, Value};

use crate::CROP_VERSION;
use crate::message::{ItemMessage, normalize_text};
use crate::salvage;

/// Bytes of a frame header: the kind and the payload's length.
pub const HEADER_LEN: usize = 5;

/// Largest JSON message a producer may send: the CROP message limit (spec §9.1, §12.2).
pub const MAX_JSON_BYTES: usize = MAX_CROP_MESSAGE_BYTES;

/// Largest data frame: the part of an asset that fits one host protocol message.
pub const MAX_DATA_BYTES: usize = MAX_ASSET_PART_BYTES;

/// Largest answer of the endpoint.
pub const MAX_ANSWER_BYTES: usize = 4 * 1024;

/// Longest name a producer gives an asset, in bytes.
pub const MAX_ASSET_NAME_BYTES: usize = 64;

/// Longest token line, its line feed included: a token is [`crate::TOKEN_HEX_LEN`] bytes, and
/// the WSL agent takes tokens of up to 128.
pub const MAX_TOKEN_LINE_BYTES: usize = 129;

/// The token line a connection begins with: `token` and a line feed.
#[must_use]
pub fn token_line(token: &str) -> Vec<u8> {
    let mut line = Vec::with_capacity(token.len() + 1);
    line.extend_from_slice(token.as_bytes());
    line.push(b'\n');
    line
}

/// What a frame holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameKind {
    /// A JSON message (`J`).
    Json,
    /// A part of an asset (`D`).
    Data,
}

impl FrameKind {
    fn byte(self) -> u8 {
        match self {
            FrameKind::Json => b'J',
            FrameKind::Data => b'D',
        }
    }
}

/// A frame's header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// What the frame holds.
    pub kind: FrameKind,
    /// The payload's length in bytes.
    pub len: u32,
}

/// A broken rule of the framing or of an answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WireError {
    /// The kind byte is neither `J` nor `D`.
    #[error("unknown frame kind {0:#04x}")]
    UnknownKind(u8),
    /// A frame is longer than its kind allows, or empty where it may not be.
    #[error("a frame of {len} bytes is out of bounds")]
    Length {
        /// The length the header gave.
        len: u32,
    },
    /// An answer is not one this protocol defines.
    #[error("not a CROP answer")]
    BadAnswer,
}

impl Header {
    /// Reads a header.
    pub fn parse(bytes: [u8; HEADER_LEN]) -> Result<Header, WireError> {
        let kind = match bytes[0] {
            b'J' => FrameKind::Json,
            b'D' => FrameKind::Data,
            other => return Err(WireError::UnknownKind(other)),
        };
        let len = u32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
        Ok(Header { kind, len })
    }

    /// The header as bytes.
    #[must_use]
    pub fn encode(self) -> [u8; HEADER_LEN] {
        let len = self.len.to_le_bytes();
        [self.kind.byte(), len[0], len[1], len[2], len[3]]
    }

    /// The payload's length, as a size.
    #[must_use]
    pub fn payload_len(self) -> usize {
        usize::try_from(self.len).unwrap_or(usize::MAX)
    }
}

/// `payload` as a frame of `kind`. A payload longer than `u32::MAX` bytes cannot be framed; its
/// length is written as `u32::MAX`, which every reader refuses.
#[must_use]
pub fn frame(kind: FrameKind, payload: &[u8]) -> Vec<u8> {
    let len = u32::try_from(payload.len()).unwrap_or(u32::MAX);
    let mut frame = Vec::with_capacity(HEADER_LEN + payload.len());
    frame.extend_from_slice(&Header { kind, len }.encode());
    frame.extend_from_slice(payload);
    frame
}

/// An asset a producer is about to upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetDeclaration {
    /// The producer's name for it, by which its items on this connection name it: 1 to
    /// [`MAX_ASSET_NAME_BYTES`] bytes of ASCII letters, digits, `.`, `_`, and `-`.
    pub name: String,
    /// Its media type (`image/png`; [`valid_media_type`]).
    pub media_type: String,
    /// Its size: 1 byte to [`MAX_ASSET_BYTES`].
    pub size: u64,
}

/// Whether `name` is an asset name ([`AssetDeclaration::name`]).
#[must_use]
pub fn valid_asset_name(name: &str) -> bool {
    (1..=MAX_ASSET_NAME_BYTES).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

impl AssetDeclaration {
    /// Checks the name, the media type, and the size.
    pub fn validate(&self) -> Result<(), String> {
        if !valid_asset_name(&self.name) {
            return Err("the asset's name is not valid".into());
        }
        if !valid_media_type(&self.media_type) {
            return Err("the asset's media type is not valid".into());
        }
        if self.size == 0 || self.size > MAX_ASSET_BYTES {
            return Err(format!("an asset has 1 to {MAX_ASSET_BYTES} bytes"));
        }
        Ok(())
    }
}

/// A producer's message (module documentation).
#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    /// An asset follows in data frames.
    Asset(AssetDeclaration),
    /// An item.
    Item(ItemMessage),
}

/// A message that is not a valid request: what an error item keeps of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invalid {
    /// Why, without any of the message's content.
    pub reason: String,
    /// Its kind, when it named a valid one.
    pub kind: Option<String>,
    /// Its fallback text as far as it could be read, made valid ([`normalize_text`],
    /// [`sanitize_fallback_text`]); empty when it had none.
    pub fallback_text: String,
}

impl Invalid {
    /// An invalid message of whose content `object` is what could be read.
    fn of(reason: impl Into<String>, object: Option<&Map<String, Value>>) -> Invalid {
        let field = |name: &str| object.and_then(|o| o.get(name)).and_then(Value::as_str);
        Invalid {
            reason: reason.into(),
            kind: field("kind").filter(|kind| valid_kind(kind)).map(str::to_owned),
            fallback_text: field("fallback_text")
                .map(|text| sanitize_fallback_text(&normalize_text(text)))
                .unwrap_or_default(),
        }
    }

    /// A message too large to read whole: of its first bytes `prefix`, what [`salvage`] finds.
    #[must_use]
    pub fn oversized(prefix: &[u8]) -> Invalid {
        let kind = salvage::top_level_string(prefix, "kind").filter(|kind| valid_kind(kind));
        Invalid {
            reason: format!("the message is larger than {MAX_JSON_BYTES} bytes"),
            kind,
            fallback_text: salvage::fallback_text(prefix),
        }
    }
}

impl Request {
    /// Reads a JSON message of a producer. Anything but a valid request is [`Invalid`], with the
    /// fallback text it carried when there was one (also from JSON that does not parse,
    /// [`salvage`]).
    pub fn parse(bytes: &[u8]) -> Result<Request, Invalid> {
        let value: Value = match serde_json::from_slice(bytes) {
            Ok(value) => value,
            Err(_) => {
                let kind = salvage::top_level_string(bytes, "kind").filter(|k| valid_kind(k));
                return Err(Invalid {
                    reason: "the message is not valid JSON".into(),
                    kind,
                    fallback_text: salvage::fallback_text(bytes),
                });
            }
        };
        let Value::Object(object) = value else {
            return Err(Invalid::of("the message is not a JSON object", None));
        };
        if object.get("crop").and_then(Value::as_u64) != Some(CROP_VERSION) {
            return Err(Invalid::of("the message is not of CROP version 1", Some(&object)));
        }
        if let Some(asset) = object.get("asset") {
            return declaration(asset)
                .map(Request::Asset)
                .map_err(|reason| Invalid::of(reason, None));
        }
        ItemMessage::from_object(&object)
            .map(Request::Item)
            .map_err(|reason| Invalid::of(reason, Some(&object)))
    }

    /// The message as JSON, for a producer.
    #[must_use]
    pub fn to_json(&self) -> Vec<u8> {
        let mut object = Map::new();
        object.insert("crop".into(), Value::from(CROP_VERSION));
        match self {
            Request::Asset(asset) => {
                let mut declared = Map::new();
                declared.insert("name".into(), Value::from(asset.name.as_str()));
                declared.insert("media_type".into(), Value::from(asset.media_type.as_str()));
                declared.insert("size".into(), Value::from(asset.size));
                object.insert("asset".into(), Value::Object(declared));
            }
            Request::Item(item) => return item.to_json(),
        }
        serde_json::to_vec(&Value::Object(object)).unwrap_or_default()
    }
}

/// An asset declaration from its JSON object.
fn declaration(value: &Value) -> Result<AssetDeclaration, String> {
    let object = value.as_object().ok_or("the asset is not a JSON object")?;
    let text = |name: &str| object.get(name).and_then(Value::as_str).map(str::to_owned);
    let asset = AssetDeclaration {
        name: text("name").ok_or("the asset has no name")?,
        media_type: text("media_type").ok_or("the asset has no media type")?,
        size: object.get("size").and_then(Value::as_u64).ok_or("the asset has no size")?,
    };
    asset.validate()?;
    Ok(asset)
}

/// The endpoint's answer to a message (module documentation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// The token was right: submissions may follow.
    Ready,
    /// The asset of this name was taken whole.
    Asset {
        /// The producer's name for it.
        name: String,
    },
    /// The item was taken.
    Item {
        /// The ID it got (a UUID).
        id: String,
        /// Why it became an error item, if it did.
        error: Option<String>,
    },
    /// The session takes no CROP now; nothing was kept.
    Unavailable,
    /// No room for another connection now; the connection ends.
    Busy,
    /// A rule of this protocol was broken; the connection ends.
    Failed {
        /// Which rule, without the message's content.
        reason: String,
    },
}

impl Answer {
    /// The answer as JSON.
    #[must_use]
    pub fn to_json(&self) -> Vec<u8> {
        let mut object = Map::new();
        let status = match self {
            Answer::Ready | Answer::Asset { .. } | Answer::Item { .. } => "ok",
            Answer::Unavailable => "unavailable",
            Answer::Busy => "busy",
            Answer::Failed { .. } => "failed",
        };
        object.insert("status".into(), Value::from(status));
        match self {
            Answer::Asset { name } => {
                object.insert("asset".into(), Value::from(name.as_str()));
            }
            Answer::Item { id, error } => {
                object.insert("item".into(), Value::from(id.as_str()));
                if let Some(error) = error {
                    object.insert("error".into(), Value::from(error.as_str()));
                }
            }
            Answer::Failed { reason } => {
                object.insert("reason".into(), Value::from(reason.as_str()));
            }
            Answer::Ready | Answer::Unavailable | Answer::Busy => {}
        }
        serde_json::to_vec(&Value::Object(object)).unwrap_or_default()
    }

    /// Reads an answer.
    pub fn parse(bytes: &[u8]) -> Result<Answer, WireError> {
        if bytes.len() > MAX_ANSWER_BYTES {
            return Err(WireError::BadAnswer);
        }
        let value: Value = serde_json::from_slice(bytes).map_err(|_| WireError::BadAnswer)?;
        let text = |name: &str| value.get(name).and_then(Value::as_str).map(str::to_owned);
        Ok(match text("status").as_deref() {
            Some("ok") => {
                if let Some(name) = text("asset") {
                    Answer::Asset { name }
                } else if let Some(id) = text("item") {
                    Answer::Item { id, error: text("error") }
                } else {
                    Answer::Ready
                }
            }
            Some("unavailable") => Answer::Unavailable,
            Some("busy") => Answer::Busy,
            Some("failed") => Answer::Failed { reason: text("reason").unwrap_or_default() },
            _ => return Err(WireError::BadAnswer),
        })
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn headers_round_trip_and_unknown_kinds_are_refused() {
        let header = Header { kind: FrameKind::Data, len: 768 * 1024 };
        assert_eq!(Header::parse(header.encode()), Ok(header));
        assert_eq!(Header::parse([b'X', 0, 0, 0, 0]), Err(WireError::UnknownKind(b'X')));
        let framed = frame(FrameKind::Json, b"{}");
        assert_eq!(framed, [b'J', 2, 0, 0, 0, b'{', b'}']);
    }

    #[test]
    fn requests_round_trip() {
        assert_eq!(token_line("ab"), b"ab\n");
        let asset = Request::Asset(AssetDeclaration {
            name: "chart.png".into(),
            media_type: "image/png".into(),
            size: 1234,
        });
        assert_eq!(Request::parse(&asset.to_json()), Ok(asset));
        let item = Request::Item(ItemMessage {
            kind: "console.text".into(),
            schema_version: 1,
            fallback_text: "hello".into(),
            payload: serde_json::json!({}),
            assets: vec!["chart.png".into()],
        });
        assert_eq!(Request::parse(&item.to_json()), Ok(item));
    }

    #[test]
    fn invalid_messages_keep_their_fallback_text() {
        let wrong_version = br#"{"crop":2,"kind":"console.text","fallback_text":"a\u001bb"}"#;
        let invalid = Request::parse(wrong_version).unwrap_err();
        assert_eq!(invalid.kind.as_deref(), Some("console.text"));
        assert_eq!(invalid.fallback_text, "ab");
        let broken = br#"{"crop":1,"kind":"console.table","fallback_text":"kept","payload":[1,"#;
        let invalid = Request::parse(broken).unwrap_err();
        assert_eq!(invalid.fallback_text, "kept");
        assert_eq!(invalid.kind.as_deref(), Some("console.table"));
        assert!(Request::parse(b"[]").is_err());
        let bad_asset = br#"{"crop":1,"asset":{"name":"a b","media_type":"image/png","size":1}}"#;
        assert!(Request::parse(bad_asset).is_err());
        let empty = br#"{"crop":1,"asset":{"name":"a","media_type":"image/png","size":0}}"#;
        assert!(Request::parse(empty).is_err());
        let huge = format!(
            r#"{{"crop":1,"asset":{{"name":"a","media_type":"image/png","size":{}}}}}"#,
            MAX_ASSET_BYTES + 1
        );
        assert!(Request::parse(huge.as_bytes()).is_err());
    }

    #[test]
    fn answers_round_trip() {
        for answer in [
            Answer::Ready,
            Answer::Asset { name: "a".into() },
            Answer::Item { id: "x".into(), error: None },
            Answer::Item { id: "x".into(), error: Some("bad".into()) },
            Answer::Unavailable,
            Answer::Busy,
            Answer::Failed { reason: "why".into() },
        ] {
            assert_eq!(Answer::parse(&answer.to_json()), Ok(answer));
        }
        assert_eq!(Answer::parse(b"{}"), Err(WireError::BadAnswer));
    }

    proptest! {
        #[test]
        fn no_input_panics_the_readers(bytes in proptest::collection::vec(any::<u8>(), 0..512)) {
            let _ = Request::parse(&bytes);
            let _ = Answer::parse(&bytes);
            let _ = Invalid::oversized(&bytes);
            if bytes.len() >= HEADER_LEN {
                let mut header = [0u8; HEADER_LEN];
                header.copy_from_slice(&bytes[..HEADER_LEN]);
                let _ = Header::parse(header);
            }
        }

        #[test]
        fn json_like_input_never_panics(text in r#"\{("crop"|"kind"|"token"|"asset"|"payload"|"fallback_text"|:|,|1|"x"|\[|\]|\{|\}| |\\u0000)*"#) {
            let _ = Request::parse(text.as_bytes());
        }
    }
}

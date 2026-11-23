//! An item message and its validation (spec §9.1, §9.5, §12.2).
//!
//! ```json
//! {"crop": 1, "kind": "console.table", "schema_version": 1,
//!  "fallback_text": "name\tms\nparse\t12.4", "payload": {...}, "assets": ["chart"]}
//! ```
//!
//! `fallback_text` is required (spec §9.1: used for search, export, accessibility, and clients
//! that cannot render the kind); line breaks are made line feeds and other control characters
//! but tab are removed from it ([`normalize_text`]). `assets` names assets uploaded before the
//! item on the same connection (at most [`MAX_ITEM_ASSETS`]); a payload refers to them by their
//! place in that list.
//!
//! [`check`] validates the payload for its kind and schema version and gives the canonical
//! payload the daemon stores and clients read: compact JSON of exactly the fields the kind
//! defines. The payloads of v1:
//!
//! | Kind | Payload |
//! |---|---|
//! | `console.table` | `{"columns": [{"name": "...", "type": "string" \| "number" \| "boolean"}], "rows": [[...]]}` ([`crate::table::Table`]) |
//! | `console.image` | `{"asset": 0, "width": 640, "height": 480, "alt": "..."}`: one asset of a [`crate::image::MEDIA_TYPES`] type; size and text optional |
//! | `console.markdown` | `{"markdown": "..."}`; without it the fallback text is the Markdown |
//! | `console.text` | `{"text": "..."}`; without it the fallback text is the text |
//!
//! Anything else (an unknown kind or schema version, a payload that does not match) is refused
//! with a reason, and the caller makes the item an error item that keeps the fallback text.

use console_domain::item::valid_kind;
use console_domain::limits::MAX_ITEM_ASSETS;
use serde::Serialize;
use serde_json::{Map, Value};

use crate::image::MEDIA_TYPES;
use crate::table::Table;
use crate::wire::valid_asset_name;
use crate::{
    CROP_VERSION, KIND_IMAGE, KIND_MARKDOWN, KIND_TABLE, KIND_TEXT, KINDS, SCHEMA_VERSION,
};

/// Most pixels an image item may declare (spec §9.5: 50 megapixels).
pub const MAX_IMAGE_PIXELS: u64 = 50_000_000;

/// Longest side an image item may declare, in pixels.
pub const MAX_IMAGE_SIDE: u32 = 1_000_000;

/// Longest alternative text of an image, in bytes.
pub const MAX_ALT_BYTES: usize = 1024;

/// An item as a producer submitted it, its payload not checked yet.
#[derive(Debug, Clone, PartialEq)]
pub struct ItemMessage {
    /// Its kind ([`valid_kind`]).
    pub kind: String,
    /// Its kind's schema version.
    pub schema_version: u32,
    /// Its fallback text, as the producer gave it.
    pub fallback_text: String,
    /// Its payload, any JSON value until [`check`] says.
    pub payload: Value,
    /// The names of the assets it refers to.
    pub assets: Vec<String>,
}

impl ItemMessage {
    /// An item from the fields of a message object; the reason when they are not one.
    pub fn from_object(object: &Map<String, Value>) -> Result<ItemMessage, String> {
        let kind = match object.get("kind").and_then(Value::as_str) {
            Some(kind) if valid_kind(kind) => kind.to_owned(),
            Some(_) => return Err("the kind is not valid".into()),
            None => return Err("the message has no kind".into()),
        };
        let schema_version = object
            .get("schema_version")
            .and_then(Value::as_u64)
            .and_then(|version| u32::try_from(version).ok())
            .ok_or("the message has no valid schema version")?;
        let fallback_text = object
            .get("fallback_text")
            .and_then(Value::as_str)
            .ok_or("the message has no fallback text")?
            .to_owned();
        let payload = object.get("payload").cloned().ok_or("the message has no payload")?;
        let assets = match object.get("assets") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(names)) if names.len() <= MAX_ITEM_ASSETS => {
                let mut assets = Vec::with_capacity(names.len());
                for name in names {
                    match name.as_str() {
                        Some(name)
                            if valid_asset_name(name) && !assets.iter().any(|a| a == name) =>
                        {
                            assets.push(name.to_owned());
                        }
                        _ => return Err("the assets are not valid".into()),
                    }
                }
                assets
            }
            Some(_) => return Err("the assets are not valid".into()),
        };
        Ok(ItemMessage { kind, schema_version, fallback_text, payload, assets })
    }

    /// The message as JSON, for a producer.
    #[must_use]
    pub fn to_json(&self) -> Vec<u8> {
        /// The message as it goes on the wire.
        #[derive(Serialize)]
        struct Wire<'a> {
            crop: u64,
            kind: &'a str,
            schema_version: u32,
            fallback_text: &'a str,
            payload: Shortest<'a>,
            #[serde(skip_serializing_if = "<[String]>::is_empty")]
            assets: &'a [String],
        }
        let wire = Wire {
            crop: CROP_VERSION,
            kind: &self.kind,
            schema_version: self.schema_version,
            fallback_text: &self.fallback_text,
            payload: Shortest(&self.payload),
            assets: &self.assets,
        };
        serde_json::to_vec(&wire).unwrap_or_default()
    }
}

/// A JSON value written with its floating-point numbers in their shortest form
/// ([`crate::table::serialize_number`]), so that a payload a producer measured by its canonical
/// text is no larger on the wire (`1e15`, not `1000000000000000.0`).
struct Shortest<'a>(&'a Value);

impl Serialize for Shortest<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{SerializeMap as _, SerializeSeq as _};
        match self.0 {
            Value::Number(number) if number.is_f64() => match number.as_f64() {
                Some(value) => crate::table::serialize_number(value, serializer),
                None => number.serialize(serializer),
            },
            Value::Array(items) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(&Shortest(item))?;
                }
                seq.end()
            }
            Value::Object(entries) => {
                let mut map = serializer.serialize_map(Some(entries.len()))?;
                for (key, value) in entries {
                    map.serialize_entry(key, &Shortest(value))?;
                }
                map.end()
            }
            other => other.serialize(serializer),
        }
    }
}

/// What an item's asset is, as the endpoint received it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AssetInfo<'a> {
    /// Its media type.
    pub media_type: &'a str,
    /// Its size in bytes.
    pub size: u64,
}

/// `text` with every line break (`\r\n`, `\r`) a line feed and every other control character
/// but tab removed: what an item's fallback text may hold.
#[must_use]
pub fn normalize_text(text: &str) -> String {
    let mut normalized = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                normalized.push('\n');
            }
            '\n' | '\t' => normalized.push(c),
            c if c.is_control() => {}
            c => normalized.push(c),
        }
    }
    normalized
}

/// Whether `text` may be shown as text: no control characters but tab, line feed, and carriage
/// return.
fn plain(text: &str) -> bool {
    !text.chars().any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
}

/// Validates `item`'s payload for its kind and schema version, given what its assets are (in
/// the order it names them), and returns the canonical payload; otherwise the reason it is an
/// error item (never any of its content).
pub fn check(item: &ItemMessage, assets: &[AssetInfo<'_>]) -> Result<String, String> {
    let kind = item.kind.as_str();
    if !KINDS.contains(&kind) {
        return Err("the kind is not one this version of Console knows".into());
    }
    if item.schema_version != SCHEMA_VERSION {
        return Err(format!("{kind} has no schema version {}", item.schema_version));
    }
    if kind != KIND_IMAGE && !assets.is_empty() {
        return Err(format!("{kind} refers to no asset"));
    }
    match kind {
        KIND_TABLE => Ok(Table::from_payload(&item.payload)?.payload_json()),
        KIND_TEXT => text_payload(&item.payload, "text"),
        KIND_MARKDOWN => text_payload(&item.payload, "markdown"),
        _ => image_payload(&item.payload, assets),
    }
}

/// `{field: text}` or `{}`, with the text's line breaks made line feeds.
fn text_payload(payload: &Value, field: &str) -> Result<String, String> {
    let object = payload.as_object().ok_or("the payload is not a JSON object")?;
    let mut canonical = Map::new();
    match object.get(field) {
        None | Some(Value::Null) => {}
        Some(Value::String(text)) if plain(text) => {
            canonical.insert(field.into(), Value::from(normalize_text(text)));
        }
        Some(_) => return Err(format!("the payload's {field} is not plain text")),
    }
    Ok(Value::Object(canonical).to_string())
}

/// The canonical image payload.
#[derive(Serialize)]
struct ImagePayload<'a> {
    asset: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    alt: Option<&'a str>,
}

fn image_payload(payload: &Value, assets: &[AssetInfo<'_>]) -> Result<String, String> {
    let object = payload.as_object().ok_or("the payload is not a JSON object")?;
    let [asset] = assets else {
        return Err("an image refers to exactly one asset".into());
    };
    if !MEDIA_TYPES.contains(&asset.media_type) {
        return Err("the image's media type is not one Console shows".into());
    }
    match object.get("asset") {
        None => {}
        Some(index) if index.as_u64() == Some(0) => {}
        Some(_) => return Err("the image's asset is not its first".into()),
    }
    let side = |name: &str| -> Result<Option<u32>, String> {
        match object.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => value
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| (1..=MAX_IMAGE_SIDE).contains(n))
                .map(Some)
                .ok_or_else(|| format!("the image's {name} is not valid")),
        }
    };
    let (width, height) = (side("width")?, side("height")?);
    if let (Some(width), Some(height)) = (width, height)
        && u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS
    {
        return Err(format!("the image has more than {MAX_IMAGE_PIXELS} pixels"));
    }
    let alt = match object.get("alt") {
        None | Some(Value::Null) => None,
        Some(Value::String(alt))
            if alt.len() <= MAX_ALT_BYTES && !alt.chars().any(char::is_control) =>
        {
            Some(alt.as_str())
        }
        Some(_) => return Err("the image's alternative text is not valid".into()),
    };
    serde_json::to_string(&ImagePayload { asset: 0, width, height, alt })
        .map_err(|_| "the payload cannot be written".to_owned())
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;

    fn item(kind: &str, payload: Value) -> ItemMessage {
        ItemMessage {
            kind: kind.into(),
            schema_version: 1,
            fallback_text: "text".into(),
            payload,
            assets: Vec::new(),
        }
    }

    const PNG: AssetInfo<'static> = AssetInfo { media_type: "image/png", size: 10 };

    #[test]
    fn text_and_markdown_payloads_are_canonical() {
        assert_eq!(check(&item("console.text", json!({})), &[]), Ok("{}".into()));
        assert_eq!(
            check(&item("console.text", json!({"text": "a\r\nb", "extra": 1})), &[]),
            Ok(r#"{"text":"a\nb"}"#.into())
        );
        assert_eq!(
            check(&item("console.markdown", json!({"markdown": "# x"})), &[]),
            Ok(r##"{"markdown":"# x"}"##.into())
        );
        assert!(check(&item("console.text", json!({"text": "\u{1b}[2J"})), &[]).is_err());
        assert!(check(&item("console.text", json!("text")), &[]).is_err());
        assert!(check(&item("console.text", json!({})), &[PNG]).is_err(), "no asset");
    }

    #[test]
    fn unknown_kinds_and_versions_are_refused() {
        assert!(check(&item("acme.chart", json!({})), &[]).is_err());
        let mut later = item("console.text", json!({}));
        later.schema_version = 2;
        assert!(check(&later, &[]).is_err());
    }

    #[test]
    fn an_image_has_one_asset_of_an_image_type_within_the_pixel_quota() {
        let image =
            |payload| ItemMessage { assets: vec!["a".into()], ..item("console.image", payload) };
        assert_eq!(
            check(&image(json!({"asset": 0, "width": 640, "height": 480, "alt": "chart"})), &[PNG]),
            Ok(r#"{"asset":0,"width":640,"height":480,"alt":"chart"}"#.into())
        );
        assert_eq!(check(&image(json!({})), &[PNG]), Ok(r#"{"asset":0}"#.into()));
        assert!(check(&image(json!({})), &[]).is_err(), "no asset");
        assert!(check(&image(json!({})), &[PNG, PNG]).is_err(), "two assets");
        let svg = AssetInfo { media_type: "image/svg+xml", size: 10 };
        assert!(check(&image(json!({})), &[svg]).is_err(), "SVG is not shown");
        assert!(check(&image(json!({"width": 10_000, "height": 10_000})), &[PNG]).is_err());
        assert!(check(&image(json!({"width": 0})), &[PNG]).is_err());
        assert!(check(&image(json!({"asset": 1})), &[PNG]).is_err());
        assert!(check(&image(json!({"alt": "a\nb"})), &[PNG]).is_err());
    }

    #[test]
    fn a_message_object_becomes_an_item_or_a_reason() {
        let object = |value: Value| value.as_object().cloned().unwrap();
        let good = object(json!({"kind": "console.text", "schema_version": 1,
            "fallback_text": "x", "payload": {}, "assets": ["a", "b"]}));
        assert_eq!(ItemMessage::from_object(&good).unwrap().assets, ["a", "b"]);
        for bad in [
            json!({"schema_version": 1, "fallback_text": "x", "payload": {}}),
            json!({"kind": "Console", "schema_version": 1, "fallback_text": "x", "payload": {}}),
            json!({"kind": "console.text", "fallback_text": "x", "payload": {}}),
            json!({"kind": "console.text", "schema_version": 1, "payload": {}}),
            json!({"kind": "console.text", "schema_version": 1, "fallback_text": "x"}),
            json!({"kind": "console.text", "schema_version": 1, "fallback_text": "x",
                   "payload": {}, "assets": ["a", "a"]}),
            json!({"kind": "console.text", "schema_version": 1, "fallback_text": "x",
                   "payload": {}, "assets": "a"}),
        ] {
            assert!(ItemMessage::from_object(&object(bad.clone())).is_err(), "{bad}");
        }
    }

    #[test]
    fn fallback_text_is_normalized() {
        assert_eq!(normalize_text("a\r\nb\rc\nd\te\u{7}\u{1b}"), "a\nb\nc\nd\te");
    }

    proptest! {
        #[test]
        fn check_never_panics(text in ".{0,64}", number in any::<i64>(), float in any::<f64>()) {
            let payloads = [
                json!(text), json!(number), json!({"text": text}), json!({"markdown": number}),
                json!({"columns": [{"name": text, "type": "number"}], "rows": [[float], [text]]}),
                json!({"asset": number, "width": number, "height": float, "alt": text}),
            ];
            for payload in payloads {
                for kind in KINDS {
                    let _ = check(&item(kind, payload.clone()), &[PNG]);
                    let _ = check(&item(kind, payload.clone()), &[]);
                }
            }
            prop_assert!(!normalize_text(&text).chars().any(|c| c.is_control() && c != '\n' && c != '\t'));
        }
    }
}

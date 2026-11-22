//! Typed output items: tables, images, Markdown, and text a local program attaches to the run it
//! belongs to through CROP (spec §2.3, §9.1, §9.5), and the assets they refer to.
//!
//! An item's *descriptor* ([`OutputItem`]) is document metadata (spec §7.4 kind 1): every
//! subscribed client holds it. Its payload and its whole fallback text are fetched on demand, its
//! assets in parts. Everything an item carries is untrusted (spec §12.1 "CROP producers"):
//! producers submit data, and a client renders it with its own trusted renderer for the kind, or
//! shows the fallback text for a kind or schema version it does not know (spec §9.1).
//!
//! The bounds here are the contract's: the CROP message limit of 1 MB for payload and fallback
//! text together, assets of at most 100 MB, and the descriptor's own bounds, so that a document's
//! metadata stays bounded ([`crate::limits`]): a descriptor's size ([`OutputItem::budget_bytes`])
//! counts against its document's budget ([`crate::document::Document::add_item`]).

use crate::ids::{AssetId, ItemId, KernelSessionId, RunId};
use crate::limits::{
    MAX_ASSET_BYTES, MAX_CROP_MESSAGE_BYTES, MAX_ITEM_ASSETS, MAX_ITEM_ERROR_BYTES,
    MAX_ITEM_KIND_BYTES, MAX_ITEM_PREVIEW_BYTES, MAX_MEDIA_TYPE_BYTES, MAX_TEXT_BYTES,
    has_control_chars,
};

/// The kind an error item takes when the kind its producer gave is not one ([`valid_kind`]):
/// a client shows it, like every error item, as its fallback text (spec §9.1).
pub const ERROR_ITEM_KIND: &str = "console.error";

/// The reason an error item gives when nothing better is known.
pub const INVALID_ITEM_REASON: &str = "the item is not valid";

/// Bytes a descriptor counts besides its texts and assets ([`OutputItem::budget_bytes`]): its IDs,
/// numbers, and field keys encoded, rounded up.
const ITEM_FIXED_BYTES: u64 = 160;

/// Bytes an asset reference counts besides its media type ([`OutputItem::budget_bytes`]).
const ASSET_FIXED_BYTES: u64 = 40;
use crate::output::{LogicalLine, OutputSource, StyledText};
use crate::time::Timestamp;

/// Why an item or an asset reference is invalid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ItemError {
    /// The kind is empty, too long, or has a character other than lowercase ASCII letters,
    /// digits, `.`, `_`, and `-`.
    #[error("invalid item kind")]
    BadKind,
    /// The fallback preview is longer than [`MAX_ITEM_PREVIEW_BYTES`] or than the whole text, or
    /// has a control character other than tab and line feed.
    #[error("invalid fallback text")]
    BadFallback,
    /// The payload and the fallback text together exceed [`MAX_CROP_MESSAGE_BYTES`].
    #[error("the item exceeds {MAX_CROP_MESSAGE_BYTES} bytes")]
    TooLarge,
    /// An error reason is empty, too long, or has a control character, or an item that is not
    /// an error has one.
    #[error("invalid error reason")]
    BadError,
    /// More than [`MAX_ITEM_ASSETS`] assets, or one listed twice.
    #[error("too many assets, or one listed twice")]
    TooManyAssets,
    /// An asset is larger than [`MAX_ASSET_BYTES`], or its media type is not `type/subtype` of
    /// at most [`MAX_MEDIA_TYPE_BYTES`] token characters.
    #[error("invalid asset reference")]
    BadAsset,
    /// The provenance's run does not match the target: an item attached to a run names that run,
    /// one attached to an `Output` cell names none.
    #[error("the provenance does not match the target")]
    BadProvenance,
}

/// What state an item is in.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ItemState {
    /// Its payload passed the daemon's validation for its kind and schema version.
    Ok,
    /// An invalid or oversized payload, or an asset over its quota: shown as an error item with
    /// its fallback text (spec §9.1, §18 Scenario J). The reason: at most
    /// [`MAX_ITEM_ERROR_BYTES`], without control characters, never payload content.
    Error(String),
}

/// An asset an item refers to (spec §9.1, §10.1): immutable bytes, fetched in parts.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AssetRef {
    /// The asset.
    pub id: AssetId,
    /// Its media type, `type/subtype` (`image/png`).
    pub media_type: String,
    /// Its size in bytes: at most [`MAX_ASSET_BYTES`].
    pub size: u64,
}

impl AssetRef {
    /// Checks the size and the media type.
    pub fn validate(&self) -> Result<(), ItemError> {
        if self.size > MAX_ASSET_BYTES || !valid_media_type(&self.media_type) {
            return Err(ItemError::BadAsset);
        }
        Ok(())
    }
}

/// Whether `text` is a media type: `type/subtype`, each a non-empty token of RFC 6838's
/// restricted name characters, at most [`MAX_MEDIA_TYPE_BYTES`] in all.
#[must_use]
pub fn valid_media_type(text: &str) -> bool {
    let token = |part: &str| {
        !part.is_empty()
            && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$&-^_.+".contains(&b))
    };
    text.len() <= MAX_MEDIA_TYPE_BYTES
        && text.split_once('/').is_some_and(|(kind, sub)| token(kind) && token(sub))
}

/// Whether `kind` is an item kind: 1 to [`MAX_ITEM_KIND_BYTES`] bytes of lowercase ASCII
/// letters, digits, `.`, `_`, and `-` (`console.table`).
#[must_use]
pub fn valid_kind(kind: &str) -> bool {
    (1..=MAX_ITEM_KIND_BYTES).contains(&kind.len())
        && kind.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
}

/// `text` as an item's fallback text may hold it: control characters other than tab and line
/// feed removed, cut to [`MAX_CROP_MESSAGE_BYTES`] at a character boundary. What an error item
/// keeps of its producer's text (host.md "Rich output (1.3)").
#[must_use]
pub fn sanitize_fallback_text(text: &str) -> String {
    let mut kept = String::with_capacity(text.len().min(MAX_CROP_MESSAGE_BYTES));
    for c in text.chars().filter(|c| !c.is_control() || *c == '\t' || *c == '\n') {
        if kept.len() + c.len_utf8() > MAX_CROP_MESSAGE_BYTES {
            break;
        }
        kept.push(c);
    }
    kept
}

/// `reason` as an error item may give it: control characters removed, cut to
/// [`MAX_ITEM_ERROR_BYTES`] at a character boundary; [`INVALID_ITEM_REASON`] when nothing is
/// left.
#[must_use]
pub fn sanitize_error_reason(reason: &str) -> String {
    let mut kept = String::new();
    for c in reason.chars().filter(|c| !c.is_control()) {
        if kept.len() + c.len_utf8() > MAX_ITEM_ERROR_BYTES {
            break;
        }
        kept.push(c);
    }
    if kept.is_empty() { INVALID_ITEM_REASON.to_owned() } else { kept }
}

/// Who made an item (spec §9.1 "Every item records its provenance").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Provenance {
    /// The kernel session whose CROP endpoint took it.
    pub kernel_session: KernelSessionId,
    /// The run in progress when it was submitted; `None` outside a run.
    pub run: Option<RunId>,
    /// The producer's process ID, when the endpoint could tell.
    pub producer_pid: Option<u32>,
}

/// The descriptor of a typed output item: what document metadata holds of it (spec §7.4 kind 1).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OutputItem {
    /// Identity.
    pub id: ItemId,
    /// What it is attached to: a run, or an `Output` cell (spec §2.3).
    pub target: OutputSource,
    /// Its kind (`console.table`, …; [`valid_kind`]).
    pub kind: String,
    /// Its kind's schema version.
    pub schema_version: u32,
    /// The start of its fallback text: at most [`MAX_ITEM_PREVIEW_BYTES`], cut at a character
    /// boundary ([`fallback_preview`]), without control characters but tab and line feed.
    pub fallback_preview: String,
    /// The length of its whole fallback text, in bytes.
    pub fallback_bytes: u64,
    /// Valid, or an error item.
    pub state: ItemState,
    /// The length of its payload, in bytes.
    pub payload_bytes: u64,
    /// The assets it refers to.
    pub assets: Vec<AssetRef>,
    /// Who made it.
    pub provenance: Provenance,
    /// When the daemon took it.
    pub created_at: Timestamp,
}

/// Whether `text` holds only characters an item's text may hold: no control character other
/// than tab and line feed.
fn item_text(text: &str) -> bool {
    !text.chars().any(|c| c.is_control() && c != '\t' && c != '\n')
}

/// The descriptor's start of a fallback text: at most [`MAX_ITEM_PREVIEW_BYTES`], cut at a
/// character boundary.
#[must_use]
pub fn fallback_preview(text: &str) -> &str {
    let mut cut = text.len().min(MAX_ITEM_PREVIEW_BYTES);
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    &text[..cut]
}

/// Checks an item's content as the daemon stores it and a client fetches it: the payload and
/// the fallback text together within [`MAX_CROP_MESSAGE_BYTES`], the fallback text without
/// control characters other than tab and line feed.
pub fn validate_content(payload: &str, fallback_text: &str) -> Result<(), ItemError> {
    if payload.len().saturating_add(fallback_text.len()) > MAX_CROP_MESSAGE_BYTES {
        return Err(ItemError::TooLarge);
    }
    if !item_text(fallback_text) {
        return Err(ItemError::BadFallback);
    }
    Ok(())
}

impl OutputItem {
    /// What the descriptor counts against its document's budget
    /// ([`crate::limits::MAX_ITEM_BYTES_PER_DOCUMENT`]): its kind, preview, and error reason,
    /// each asset's media type, and a fixed amount for everything else; at least its encoded
    /// size.
    #[must_use]
    pub fn budget_bytes(&self) -> u64 {
        let len = |text: &str| u64::try_from(text.len()).unwrap_or(u64::MAX);
        let reason = match &self.state {
            ItemState::Ok => 0,
            ItemState::Error(reason) => len(reason),
        };
        let assets: u64 = self
            .assets
            .iter()
            .map(|asset| ASSET_FIXED_BYTES.saturating_add(len(&asset.media_type)))
            .fold(0, u64::saturating_add);
        ITEM_FIXED_BYTES
            .saturating_add(len(&self.kind))
            .saturating_add(len(&self.fallback_preview))
            .saturating_add(reason)
            .saturating_add(assets)
    }

    /// Checks the descriptor on its own: its kind, its preview, the CROP message limit, an
    /// error reason exactly on an error item, its assets, and a provenance that matches its
    /// target.
    pub fn validate(&self) -> Result<(), ItemError> {
        if !valid_kind(&self.kind) {
            return Err(ItemError::BadKind);
        }
        let preview = self.fallback_preview.len();
        if preview > MAX_ITEM_PREVIEW_BYTES
            || u64::try_from(preview).unwrap_or(u64::MAX) > self.fallback_bytes
            || (preview < MAX_ITEM_PREVIEW_BYTES.saturating_sub(3)
                && u64::try_from(preview).unwrap_or(u64::MAX) != self.fallback_bytes)
            || !item_text(&self.fallback_preview)
        {
            return Err(ItemError::BadFallback);
        }
        let limit = u64::try_from(MAX_CROP_MESSAGE_BYTES).unwrap_or(u64::MAX);
        if self.fallback_bytes.saturating_add(self.payload_bytes) > limit {
            return Err(ItemError::TooLarge);
        }
        if let ItemState::Error(reason) = &self.state
            && (reason.is_empty()
                || reason.len() > MAX_ITEM_ERROR_BYTES
                || has_control_chars(reason))
        {
            return Err(ItemError::BadError);
        }
        if self.assets.len() > MAX_ITEM_ASSETS {
            return Err(ItemError::TooManyAssets);
        }
        let mut ids: Vec<AssetId> = self.assets.iter().map(|asset| asset.id).collect();
        ids.sort();
        ids.dedup();
        if ids.len() != self.assets.len() {
            return Err(ItemError::TooManyAssets);
        }
        for asset in &self.assets {
            asset.validate()?;
        }
        let matches = match self.target {
            OutputSource::Run(run) => self.provenance.run == Some(run),
            OutputSource::Cell(_) => self.provenance.run.is_none(),
        };
        if !matches {
            return Err(ItemError::BadProvenance);
        }
        Ok(())
    }
}

/// An item's fallback text as output lines, the form a search of it takes (client.md "Search",
/// item scope): one logical line per line feed, each cut into segments of at most
/// [`MAX_TEXT_BYTES`] at character boundaries, every segment but a line's last with
/// `continues`. Tabs become spaces, the way output shows them. The daemon and every client cut
/// the same way, so positions agree.
///
/// The lines are made one at a time, as they are read: a search of a whole fallback text of
/// 1 MB holds one segment, never the text as lines ([`crate::search::SearchQuery::item_page`]).
pub fn fallback_lines(text: &str) -> impl Iterator<Item = LogicalLine> + '_ {
    text.split('\n').flat_map(|line| {
        let mut rest = Some(line);
        std::iter::from_fn(move || {
            let current = rest?;
            let mut cut = current.len().min(MAX_TEXT_BYTES);
            while !current.is_char_boundary(cut) {
                cut -= 1;
            }
            let (segment, tail) = current.split_at(cut);
            let continues = !tail.is_empty();
            rest = continues.then_some(tail);
            // A tab and a space are one byte each, so the cut is the same. Without control
            // characters (checked with the content) and within the bound.
            let text = StyledText::plain(segment.replace('\t', " ")).unwrap_or_default();
            Some(LogicalLine::segment(text, 0, continues))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::CellId;

    fn item() -> OutputItem {
        let run = RunId::new();
        OutputItem {
            id: ItemId::new(),
            target: OutputSource::Run(run),
            kind: "console.table".into(),
            schema_version: 1,
            fallback_preview: "parse 12.4\nrender 8.1".into(),
            fallback_bytes: 21,
            state: ItemState::Ok,
            payload_bytes: 120,
            assets: Vec::new(),
            provenance: Provenance {
                kernel_session: KernelSessionId::new(),
                run: Some(run),
                producer_pid: Some(4242),
            },
            created_at: Timestamp(7),
        }
    }

    #[test]
    fn a_descriptor_is_bounded_and_matches_its_target() {
        assert_eq!(item().validate(), Ok(()));
        let long = "k".repeat(MAX_ITEM_KIND_BYTES + 1);
        for kind in ["", "Console.Table", "console table", long.as_str()] {
            assert_eq!(
                OutputItem { kind: kind.into(), ..item() }.validate(),
                Err(ItemError::BadKind)
            );
        }
        assert!(valid_kind("console.table") && valid_kind("x-1_2"));
        let bell = OutputItem { fallback_preview: "a\u{7}".into(), fallback_bytes: 2, ..item() };
        assert_eq!(bell.validate(), Err(ItemError::BadFallback));
        let longer = OutputItem { fallback_bytes: 3, ..item() };
        assert_eq!(longer.validate(), Err(ItemError::BadFallback), "a short preview is the whole");
        let preview = "é".repeat(MAX_ITEM_PREVIEW_BYTES / 2);
        let cut = OutputItem { fallback_preview: preview, fallback_bytes: 900_000, ..item() };
        assert_eq!(cut.validate(), Ok(()));
        let huge = OutputItem { payload_bytes: MAX_CROP_MESSAGE_BYTES as u64, ..item() };
        assert_eq!(huge.validate(), Err(ItemError::TooLarge));
        let error = OutputItem { state: ItemState::Error("not valid JSON".into()), ..item() };
        assert_eq!(error.validate(), Ok(()));
        let silent = OutputItem { state: ItemState::Error(String::new()), ..item() };
        assert_eq!(silent.validate(), Err(ItemError::BadError));
        let orphan = OutputItem { target: OutputSource::Cell(CellId::new()), ..item() };
        assert_eq!(orphan.validate(), Err(ItemError::BadProvenance));
    }

    #[test]
    fn assets_are_bounded_and_typed() {
        let asset =
            AssetRef { id: AssetId::new(), media_type: "image/png".into(), size: MAX_ASSET_BYTES };
        assert_eq!(OutputItem { assets: vec![asset.clone()], ..item() }.validate(), Ok(()));
        let big = AssetRef { size: MAX_ASSET_BYTES + 1, ..asset.clone() };
        assert_eq!(OutputItem { assets: vec![big], ..item() }.validate(), Err(ItemError::BadAsset));
        for media in ["image", "image/", "/png", "image/p ng", "image/png\n"] {
            assert!(!valid_media_type(media), "{media:?}");
        }
        let twice = OutputItem { assets: vec![asset.clone(), asset], ..item() };
        assert_eq!(twice.validate(), Err(ItemError::TooManyAssets));
    }

    #[test]
    fn content_fits_the_crop_message_limit() {
        assert_eq!(validate_content("{}", "a\tb\nc"), Ok(()));
        let half = "x".repeat(MAX_CROP_MESSAGE_BYTES / 2);
        assert_eq!(validate_content(&half, &half), Ok(()));
        assert_eq!(validate_content(&half, &format!("{half}x")), Err(ItemError::TooLarge));
        assert_eq!(validate_content("", "\u{1b}[2J"), Err(ItemError::BadFallback));
        let text = "é".repeat(MAX_ITEM_PREVIEW_BYTES);
        let preview = fallback_preview(&text);
        assert!(preview.len() <= MAX_ITEM_PREVIEW_BYTES && text.starts_with(preview));
    }

    #[test]
    fn fallback_text_is_cut_into_lines_and_segments_like_output() {
        let lines: Vec<LogicalLine> = fallback_lines("a\tb\n\nc").collect();
        let texts: Vec<&str> = lines.iter().map(|line| line.text.text()).collect();
        assert_eq!(texts, ["a b", "", "c"]);
        assert!(lines.iter().all(|line| !line.continues));
        let long = "é".repeat(MAX_TEXT_BYTES);
        let lines: Vec<LogicalLine> = fallback_lines(&long).collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].continues && !lines[1].continues);
        assert_eq!(lines.iter().map(|line| line.text.text()).collect::<String>(), long);
        assert!(lines.iter().all(|line| line.validate().is_ok()));
        // A tab at a cut stays where it is: a space of the same length.
        let tabs = format!("{}\t{}", "x".repeat(MAX_TEXT_BYTES - 1), "y");
        let lines: Vec<LogicalLine> = fallback_lines(&tabs).collect();
        assert_eq!(lines[0].text.text(), format!("{} ", "x".repeat(MAX_TEXT_BYTES - 1)));
        assert_eq!(lines[1].text.text(), "y");
        assert_eq!(fallback_lines("").count(), 1, "an empty text is one empty line");
    }

    #[test]
    fn what_an_error_item_keeps_is_valid() {
        let text = format!("ok\tline\n\u{1b}[2J{}", "é".repeat(MAX_CROP_MESSAGE_BYTES));
        let kept = sanitize_fallback_text(&text);
        assert!(kept.starts_with("ok\tline\n[2J"));
        assert!(kept.len() <= MAX_CROP_MESSAGE_BYTES);
        assert_eq!(validate_content("", &kept), Ok(()));
        assert_eq!(sanitize_error_reason("\u{7}"), INVALID_ITEM_REASON);
        let reason = sanitize_error_reason(&"ü".repeat(MAX_ITEM_ERROR_BYTES));
        assert!(reason.len() <= MAX_ITEM_ERROR_BYTES && !has_control_chars(&reason));
        assert!(valid_kind(ERROR_ITEM_KIND));
    }

    #[test]
    fn a_descriptor_counts_its_texts_and_assets() {
        let plain = item();
        let base = plain.budget_bytes();
        assert_eq!(base, ITEM_FIXED_BYTES + 13 + 21, "kind and preview");
        let asset =
            AssetRef { id: AssetId::new(), media_type: "image/png".into(), size: MAX_ASSET_BYTES };
        let with_asset = OutputItem { assets: vec![asset], ..plain.clone() };
        assert_eq!(with_asset.budget_bytes(), base + ASSET_FIXED_BYTES + 9);
        let error = OutputItem { state: ItemState::Error("bad".into()), ..plain };
        assert_eq!(error.budget_bytes(), base + 3);
    }
}

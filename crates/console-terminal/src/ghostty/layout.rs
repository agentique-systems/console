//! The packed cell layout of the linked libghostty-vt, read from its type manifest (spec §5.7).
//!
//! A `GhosttyCell` is a `u64` whose bit fields are described by the manifest that
//! `ghostty_type_json` returns ("Boundary-sensitive callers can decode the packed value using the
//! GhosttyCell descriptor"; screen.h). Decoding the cells of a whole row in Rust replaces several
//! foreign calls per cell. The layout is read from the library that is linked, once, and
//! validated: a manifest this module does not understand is an error, never a guess.

use std::sync::OnceLock;

use serde_json::Value;

/// One bit field of a packed value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Field {
    /// Position of the lowest bit.
    pub lsb: u32,
    /// Number of bits (1..=32).
    pub width: u32,
}

impl Field {
    #[inline]
    fn get(self, raw: u64) -> u64 {
        (raw >> self.lsb) & ((1u64 << self.width) - 1)
    }
}

/// What a cell holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Content {
    /// One codepoint; 0 for an empty cell.
    Codepoint(u32),
    /// The first codepoint of a cluster; the rest is read with a separate call.
    Grapheme(u32),
    /// No text; background colour from the palette.
    BgPalette(u8),
    /// No text; background colour as RGB.
    BgRgb(u8, u8, u8),
}

/// How wide a cell is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Width {
    Narrow,
    Wide,
    /// The second half of a wide character.
    SpacerTail,
    /// Padding at the end of a row before a wide character that did not fit.
    SpacerHead,
}

/// The fields of one cell that Console reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DecodedCell {
    pub content: Content,
    /// 0 is the default style; any other id is looked up with a separate call.
    pub style_id: u16,
    pub width: Width,
}

/// Recognizes plain cells, the fast path for runs of text: narrow cells that hold one codepoint
/// (or nothing), with one mask comparison.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PlainProbe {
    mask: u64,
    value: u64,
    style_id: Field,
    codepoint: Field,
}

impl PlainProbe {
    /// The style id and codepoint of a plain cell, or `None` for any other cell.
    #[inline]
    pub(crate) fn check(&self, raw: u64) -> Option<(u16, u32)> {
        // The field widths are validated to fit the target types (see `from_manifest`).
        (raw & self.mask == self.value)
            .then(|| (self.style_id.get(raw) as u16, self.codepoint.get(raw) as u32))
    }
}

/// Bit fields and enum values of `GhosttyCell` in the linked library.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CellLayout {
    pub content_tag: Field,
    pub codepoint: Field,
    pub palette_index: Field,
    pub red: Field,
    pub green: Field,
    pub blue: Field,
    pub style_id: Field,
    pub wide: Field,
    /// `GhosttyCellContentTag` values: codepoint, grapheme, palette background, RGB background.
    pub tags: [u64; 4],
    /// `GhosttyCellWide` values: narrow, wide, spacer tail, spacer head.
    pub widths: [u64; 4],
}

impl CellLayout {
    /// Decodes one packed cell. Unknown tag or width values read as an empty narrow cell.
    pub(crate) fn decode(&self, raw: u64) -> DecodedCell {
        let tag = self.content_tag.get(raw);
        // The field widths are validated to fit the target types (see `from_manifest`).
        let codepoint = self.codepoint.get(raw) as u32;
        let byte = |field: Field| field.get(raw) as u8;
        let content = if tag == self.tags[0] {
            Content::Codepoint(codepoint)
        } else if tag == self.tags[1] {
            Content::Grapheme(codepoint)
        } else if tag == self.tags[2] {
            Content::BgPalette(byte(self.palette_index))
        } else if tag == self.tags[3] {
            Content::BgRgb(byte(self.red), byte(self.green), byte(self.blue))
        } else {
            Content::Codepoint(0)
        };
        let wide = self.wide.get(raw);
        let width = match self.widths.iter().position(|&value| value == wide) {
            Some(1) => Width::Wide,
            Some(2) => Width::SpacerTail,
            Some(3) => Width::SpacerHead,
            _ => Width::Narrow,
        };
        DecodedCell { content, style_id: self.style_id.get(raw) as u16, width }
    }

    /// The test for plain cells, see [`PlainProbe`].
    pub(crate) fn plain_probe(&self) -> PlainProbe {
        let mask = (((1u64 << self.content_tag.width) - 1) << self.content_tag.lsb)
            | (((1u64 << self.wide.width) - 1) << self.wide.lsb);
        let value = (self.tags[0] << self.content_tag.lsb) | (self.widths[0] << self.wide.lsb);
        PlainProbe { mask, value, style_id: self.style_id, codepoint: self.codepoint }
    }

    /// The layout of the linked library, read once.
    pub(crate) fn linked() -> Result<&'static CellLayout, String> {
        static LAYOUT: OnceLock<Result<CellLayout, String>> = OnceLock::new();
        LAYOUT
            .get_or_init(|| CellLayout::from_manifest(&super::manifest_json()))
            .as_ref()
            .map_err(Clone::clone)
    }

    /// Reads the layout from a manifest, checking every fact the decoder relies on.
    pub(crate) fn from_manifest(json: &str) -> Result<CellLayout, String> {
        let manifest: Value =
            serde_json::from_str(json).map_err(|error| format!("manifest is not JSON: {error}"))?;
        let schema = manifest.get("schema").and_then(Value::as_u64);
        if schema != Some(1) {
            return Err(format!("manifest schema {schema:?}, expected 1"));
        }
        let abi = &manifest["abi"];
        if abi["endian"].as_str()
            != Some(if cfg!(target_endian = "little") { "little" } else { "big" })
        {
            return Err(format!("library endianness {} differs from Console's", abi["endian"]));
        }
        if abi["pointer_size"].as_u64() != Some(std::mem::size_of::<usize>() as u64) {
            return Err(format!(
                "library pointer size {} differs from Console's",
                abi["pointer_size"]
            ));
        }
        let types = &manifest["types"];
        let cell = &types["GhosttyCell"];
        if cell["kind"].as_str() != Some("packed")
            || cell["underlying"].as_str() != Some("u64")
            || cell["size"].as_u64() != Some(8)
        {
            return Err(format!("GhosttyCell is not a packed u64: {cell}"));
        }
        let bits = &cell["bits"];
        let content = &bits["content"];
        let base = number(&content["lsb"], "content.lsb")?;
        let arms = &content["arms"];
        let arm = |arm: &str, field: &str| -> Result<Field, String> {
            let inner = field_of(&arms[arm]["bits"][field], &format!("content.{arm}.{field}"))?;
            Ok(Field { lsb: base + inner.lsb, width: inner.width })
        };
        let layout = CellLayout {
            content_tag: field_of(&bits["content_tag"], "content_tag")?,
            codepoint: arm("CODEPOINT", "codepoint")?,
            palette_index: arm("BG_COLOR_PALETTE", "index")?,
            red: arm("BG_COLOR_RGB", "r")?,
            green: arm("BG_COLOR_RGB", "g")?,
            blue: arm("BG_COLOR_RGB", "b")?,
            style_id: field_of(&bits["style_id"], "style_id")?,
            wide: field_of(&bits["wide"], "wide")?,
            tags: values(
                &types["GhosttyCellContentTag"],
                ["CODEPOINT", "CODEPOINT_GRAPHEME", "BG_COLOR_PALETTE", "BG_COLOR_RGB"],
            )?,
            widths: values(
                &types["GhosttyCellWide"],
                ["NARROW", "WIDE", "SPACER_TAIL", "SPACER_HEAD"],
            )?,
        };
        if arm("CODEPOINT_GRAPHEME", "codepoint")? != layout.codepoint {
            return Err("the two codepoint arms differ".to_owned());
        }
        let fits = |field: Field, max: u32| field.width <= max && field.lsb + field.width <= 64;
        let ok = fits(layout.codepoint, 21)
            && [layout.palette_index, layout.red, layout.green, layout.blue]
                .iter()
                .all(|&field| fits(field, 8))
            && fits(layout.style_id, 16)
            && fits(layout.content_tag, 8)
            && fits(layout.wide, 8)
            && fits(Field { lsb: base, width: number(&content["width"], "content.width")? }, 32);
        if !ok {
            return Err(format!("a GhosttyCell field does not fit its type: {layout:?}"));
        }
        Ok(layout)
    }
}

fn number(value: &Value, what: &str) -> Result<u32, String> {
    value
        .as_u64()
        .and_then(|number| u32::try_from(number).ok())
        .ok_or_else(|| format!("manifest: `{what}` is missing or not a number"))
}

fn field_of(value: &Value, what: &str) -> Result<Field, String> {
    let field = Field {
        lsb: number(&value["lsb"], &format!("{what}.lsb"))?,
        width: number(&value["width"], &format!("{what}.width"))?,
    };
    if field.width == 0 || field.width > 32 {
        return Err(format!("manifest: `{what}` has width {}", field.width));
    }
    Ok(field)
}

fn values(enumeration: &Value, names: [&str; 4]) -> Result<[u64; 4], String> {
    let mut out = [0u64; 4];
    for (slot, name) in out.iter_mut().zip(names) {
        *slot = enumeration["values"][name]
            .as_u64()
            .ok_or_else(|| format!("manifest: enum value `{name}` is missing"))?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The layout of libghostty-vt 1.0.1 as its manifest describes it. When the pin moves and
    /// this fails, read the new manifest, check the decoder still covers every field, and
    /// update this table.
    #[test]
    fn the_pinned_release_has_the_expected_cell_layout() {
        let layout = CellLayout::linked().expect("the linked library's layout is readable");
        let field = |lsb, width| Field { lsb, width };
        assert_eq!(
            *layout,
            CellLayout {
                content_tag: field(0, 2),
                codepoint: field(2, 21),
                palette_index: field(2, 8),
                red: field(2, 8),
                green: field(10, 8),
                blue: field(18, 8),
                style_id: field(26, 16),
                wide: field(42, 2),
                tags: [0, 1, 2, 3],
                widths: [0, 1, 2, 3],
            }
        );
    }

    #[test]
    fn manifests_that_do_not_fit_are_refused() {
        let json = super::super::manifest_json();
        assert!(CellLayout::from_manifest(&json).is_ok());
        let original: Value = serde_json::from_str(&json).unwrap();
        type Edit = (&'static str, fn(&mut Value));
        let edits: [Edit; 6] = [
            ("schema 2", |m| m["schema"] = 2.into()),
            ("big endian", |m| m["abi"]["endian"] = "middle".into()),
            ("u128 cells", |m| m["types"]["GhosttyCell"]["underlying"] = "u128".into()),
            ("33-bit codepoint", |m| {
                m["types"]["GhosttyCell"]["bits"]["content"]["arms"]["CODEPOINT"]["bits"]["codepoint"]
                    ["width"] = 33.into()
            }),
            ("no wide field", |m| {
                m["types"]["GhosttyCell"]["bits"].as_object_mut().unwrap().remove("wide");
            }),
            ("no SPACER_HEAD", |m| {
                m["types"]["GhosttyCellWide"]["values"]
                    .as_object_mut()
                    .unwrap()
                    .remove("SPACER_HEAD");
            }),
        ];
        for (what, edit) in edits {
            let mut manifest = original.clone();
            edit(&mut manifest);
            assert!(CellLayout::from_manifest(&manifest.to_string()).is_err(), "{what}");
        }
        assert!(CellLayout::from_manifest("not json").is_err());
        assert!(CellLayout::from_manifest("{\"schema\": 1}").is_err());
    }

    #[test]
    fn decoding_follows_the_fields() {
        let layout = CellLayout::linked().unwrap();
        // Tag 0, codepoint 'x', style 7, wide.
        let raw = u64::from(u32::from('x')) << 2 | 7 << 26 | 1 << 42;
        assert_eq!(
            layout.decode(raw),
            DecodedCell { content: Content::Codepoint(0x78), style_id: 7, width: Width::Wide }
        );
        let rgb = 3 | (1 << 2) | (2 << 10) | (3 << 18);
        assert_eq!(layout.decode(rgb).content, Content::BgRgb(1, 2, 3));
        assert_eq!(layout.decode(2 | (200 << 2)).content, Content::BgPalette(200));
        assert_eq!(layout.decode(3 << 42).width, Width::SpacerHead);
        let probe = layout.plain_probe();
        assert_eq!(probe.check(raw & !(1 << 42)), Some((7, 0x78)));
        assert_eq!(probe.check(raw), None, "a wide cell is not plain");
        assert_eq!(probe.check(rgb), None, "a background cell is not plain");
        assert_eq!(probe.check(1 | (0x41 << 2)), None, "a cluster is not plain");
        assert_eq!(probe.check(0), Some((0, 0)), "an empty cell is plain");
    }
}

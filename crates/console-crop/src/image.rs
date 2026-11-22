//! Image formats a `console.image` item may carry, recognised by their first bytes (spec §9.2:
//! `console show` renders images; §9.5: images are decoded under quotas, by the GUI, off its UI
//! thread).
//!
//! This is no decoder: [`sniff`] reads the signature and, where the format puts it in a fixed
//! place near the start, the size in pixels. Every read is bounds-checked; a truncated or
//! malformed header gives no size, never a panic.

/// The media types of image assets Console shows.
pub const MEDIA_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

/// What the first bytes of an image say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageInfo {
    /// Its media type, one of [`MEDIA_TYPES`].
    pub media_type: &'static str,
    /// Its width in pixels, when the header gives one.
    pub width: Option<u32>,
    /// Its height in pixels, when the header gives one.
    pub height: Option<u32>,
}

fn be16(bytes: &[u8], at: usize) -> Option<u32> {
    let pair = bytes.get(at..at.checked_add(2)?)?;
    Some(u32::from(u16::from_be_bytes([pair[0], pair[1]])))
}

fn le16(bytes: &[u8], at: usize) -> Option<u32> {
    let pair = bytes.get(at..at.checked_add(2)?)?;
    Some(u32::from(u16::from_le_bytes([pair[0], pair[1]])))
}

fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    let quad = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes([quad[0], quad[1], quad[2], quad[3]]))
}

fn le24(bytes: &[u8], at: usize) -> Option<u32> {
    let three = bytes.get(at..at.checked_add(3)?)?;
    Some(u32::from(three[0]) | u32::from(three[1]) << 8 | u32::from(three[2]) << 16)
}

/// The format and, when it can be read, the size of the image whose first bytes are `bytes`;
/// `None` when they are no image of [`MEDIA_TYPES`].
#[must_use]
pub fn sniff(bytes: &[u8]) -> Option<ImageInfo> {
    let info = |media_type, size: Option<(u32, u32)>| {
        let size = size.filter(|(w, h)| *w > 0 && *h > 0);
        ImageInfo { media_type, width: size.map(|s| s.0), height: size.map(|s| s.1) }
    };
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let size = (bytes.get(12..16) == Some(&b"IHDR"[..]))
            .then(|| Some((be32(bytes, 16)?, be32(bytes, 20)?)))
            .flatten();
        return Some(info("image/png", size));
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        let size = le16(bytes, 6).zip(le16(bytes, 8));
        return Some(info("image/gif", size));
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some(info("image/jpeg", jpeg_size(bytes)));
    }
    if bytes.get(0..4) == Some(&b"RIFF"[..]) && bytes.get(8..12) == Some(&b"WEBP"[..]) {
        return Some(info("image/webp", webp_size(bytes)));
    }
    None
}

/// The size in a JPEG's first start-of-frame segment, found by walking the segments.
fn jpeg_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let mut at = 2;
    loop {
        // Fill bytes before a marker.
        while bytes.get(at) == Some(&0xFF) && bytes.get(at + 1) == Some(&0xFF) {
            at += 1;
        }
        if *bytes.get(at)? != 0xFF {
            return None;
        }
        let marker = *bytes.get(at + 1)?;
        match marker {
            // Start of frame (not DHT 0xC4, JPG 0xC8, DAC 0xCC): precision, height, width.
            0xC0..=0xCF if !matches!(marker, 0xC4 | 0xC8 | 0xCC) => {
                return Some((be16(bytes, at + 7)?, be16(bytes, at + 5)?));
            }
            // Markers without a length.
            0x01 | 0xD0..=0xD8 => at += 2,
            // Start of scan or end of image before a frame: no size.
            0xD9 | 0xDA => return None,
            _ => {
                let length = usize::try_from(be16(bytes, at + 2)?).ok()?;
                if length < 2 {
                    return None;
                }
                at = at.checked_add(2 + length)?;
            }
        }
    }
}

/// The size of a WebP image from its first chunk (`VP8 `, `VP8L`, or `VP8X`).
fn webp_size(bytes: &[u8]) -> Option<(u32, u32)> {
    match bytes.get(12..16)? {
        b"VP8X" => Some((le24(bytes, 24)? + 1, le24(bytes, 27)? + 1)),
        b"VP8 " => Some((le16(bytes, 26)? & 0x3FFF, le16(bytes, 28)? & 0x3FFF)),
        b"VP8L" => {
            if *bytes.get(20)? != 0x2F {
                return None;
            }
            let b = bytes.get(21..25)?;
            let (b0, b1, b2, b3) =
                (u32::from(b[0]), u32::from(b[1]), u32::from(b[2]), u32::from(b[3]));
            let width = 1 + (((b1 & 0x3F) << 8) | b0);
            let height = 1 + (((b3 & 0x0F) << 10) | (b2 << 2) | ((b1 & 0xC0) >> 6));
            Some((width, height))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
        bytes
    }

    #[test]
    fn formats_and_sizes_are_recognised() {
        let info = sniff(&png(640, 480)).unwrap();
        assert_eq!((info.media_type, info.width, info.height), ("image/png", Some(640), Some(480)));
        assert_eq!(sniff(&png(640, 480)[..14]).unwrap().width, None, "truncated: no size");
        let gif = b"GIF89a\x80\x02\xe0\x01";
        assert_eq!(sniff(gif).unwrap().height, Some(480));
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0, 0];
        jpeg.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08, 0x01, 0xE0, 0x02, 0x80]);
        let info = sniff(&jpeg).unwrap();
        assert_eq!(
            (info.media_type, info.width, info.height),
            ("image/jpeg", Some(640), Some(480))
        );
        let mut webp = b"RIFF\0\0\0\0WEBPVP8X\x0a\0\0\0\0\0\0\0".to_vec();
        webp.extend_from_slice(&[0x7F, 0x02, 0x00, 0xDF, 0x01, 0x00]);
        let info = sniff(&webp).unwrap();
        assert_eq!((info.width, info.height), (Some(640), Some(480)));
        assert_eq!(sniff(b"<svg/>"), None);
        assert_eq!(sniff(&png(0, 10)).unwrap().width, None, "a zero size is none");
    }

    proptest! {
        #[test]
        fn no_header_panics(tail in proptest::collection::vec(any::<u8>(), 0..64)) {
            let prefixes: [&[u8]; 6] = [
                b"\x89PNG\r\n\x1a\n",
                b"GIF89a",
                &[0xFF, 0xD8, 0xFF],
                b"RIFF\0\0\0\0WEBPVP8L",
                b"RIFF\0\0\0\0WEBPVP8 ",
                b"",
            ];
            for prefix in prefixes {
                let mut bytes = prefix.to_vec();
                bytes.extend_from_slice(&tail);
                let _ = sniff(&bytes);
            }
        }
    }
}

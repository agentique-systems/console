//! `console.image` items: recognising, decoding, and budgeting their pixels (spec §9.2, §9.5,
//! §12.2). GPUI-free.
//!
//! Everything about an image is untrusted: the producer's declared media type and size are not
//! believed. What the bytes are is recognised from the bytes ([`check_header`], with
//! `console-crop`'s sniffer), and only the four formats of CROP v1 are ever decoded, each with
//! its own decoder; nothing guesses a format.
//!
//! * **Quotas (spec §9.5).** An image of more than [`MAX_IMAGE_PIXELS`] or more than
//!   [`MAX_IMAGE_DECODED_BYTES`] decoded is refused: from its header when the header gives its
//!   size, before the rest is fetched (the link checks the first part), and again from the
//!   decoder's own size before anything is allocated ([`decode`]). The decoder's allocations are
//!   capped as well. What one kernel session's images take decoded is at most
//!   [`MAX_SESSION_IMAGE_BYTES`] ([`ImageBudget`]): a new image evicts the session's images that
//!   are not in view, least recently shown first, and is refused when even that leaves no room.
//! * **Off the window's thread.** [`decode`] is called on a background thread; it returns
//!   pixels in the order GPUI draws (BGRA), scaled down to at most [`MAX_DISPLAY_SIDE`] on its
//!   longer side, so what the window keeps and uploads is small whatever the image.
//! * **Never a panic.** A decoder that panics on hostile bytes is caught: the image is refused
//!   as undecodable.
//!
//! A refused image is shown as an error item with its fallback text, saying why.

use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::panic::{AssertUnwindSafe, catch_unwind};

use console_crop::image::{ImageInfo, sniff};
use console_domain::ids::{ItemId, KernelSessionId};

/// What a session's budget holds an image by: its pane's store and its item (two panes that
/// show one item each hold their own pixels).
pub type ImageKey = (u64, ItemId);
pub use console_domain::limits::{
    MAX_IMAGE_DECODED_BYTES, MAX_IMAGE_PIXELS, MAX_SESSION_IMAGE_BYTES,
};
use image::{DynamicImage, ImageDecoder as _, ImageFormat, ImageReader, Limits};

/// The longer side of the pixels the window keeps of an image *(tunable)*: a larger image is
/// scaled down to it once, when it is decoded.
pub const MAX_DISPLAY_SIDE: u32 = 2048;

/// The first bytes of an image fetched and checked before the rest *(tunable)*: enough for the
/// size in every format's header, which in a JPEG may follow its metadata.
pub const HEADER_BYTES: u32 = 64 * 1024;

/// What a decoder may allocate besides the image itself *(tunable)*: its tables and buffers.
const DECODER_HEADROOM: u64 = 32 * 1024 * 1024;

/// The pixels kept of an image at most: [`MAX_DISPLAY_SIDE`] squared, four bytes each.
const DISPLAY_BYTES: u64 = (MAX_DISPLAY_SIDE as u64) * (MAX_DISPLAY_SIDE as u64) * 4;

/// The most memory decoding one image may take at once *(tunable)*: its compressed bytes, its
/// pixels decoded, the decoder's working memory, and the pixels kept ([`peak_bytes`]). The
/// whole of a kernel session's budget.
pub const MAX_DECODE_PEAK: u64 = MAX_SESSION_IMAGE_BYTES;

/// Why an image is not shown (its item shows its fallback text and this, spec §9.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ImageRefusal {
    /// The bytes are no PNG, JPEG, GIF or WebP image, whatever the producer declared.
    #[error("the asset is not a PNG, JPEG, GIF or WebP image")]
    NotAnImage,
    /// More than [`MAX_IMAGE_PIXELS`].
    #[error("the image has more than 50 megapixels")]
    TooManyPixels,
    /// More than [`MAX_IMAGE_DECODED_BYTES`] decoded.
    #[error("the image takes more than 100 MB decoded")]
    TooLarge,
    /// Its kernel session's images take [`MAX_SESSION_IMAGE_BYTES`] already, all of them in
    /// view.
    #[error("the images of this kernel session take 256 MB decoded already")]
    OverSessionBudget,
    /// The decoder found the bytes broken.
    #[error("the image could not be decoded")]
    Undecodable,
    /// The asset is gone (evicted by the daemon's quota) or could not be fetched.
    #[error("the image is not available")]
    Unavailable,
    /// Decoding it would take more than [`MAX_DECODE_PEAK`] at once.
    #[error("decoding the image would take more than 256 MB")]
    TooCostly,
}

/// The format and, where the header says, the size of the image whose first bytes are
/// `bytes`, recognised from the bytes; refused when they are no image of CROP v1 or the header
/// already shows more than [`MAX_IMAGE_PIXELS`].
pub fn check_header(bytes: &[u8]) -> Result<ImageInfo, ImageRefusal> {
    let info = sniff(bytes).ok_or(ImageRefusal::NotAnImage)?;
    if let (Some(width), Some(height)) = (info.width, info.height)
        && u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS
    {
        return Err(ImageRefusal::TooManyPixels);
    }
    Ok(info)
}

/// Checks the size a decoder reports for an image before it decodes anything: `width` ×
/// `height` pixels, `decoded_bytes` in the decoder's own pixel format (spec §9.5).
pub fn check_decoded(width: u32, height: u32, decoded_bytes: u64) -> Result<(), ImageRefusal> {
    if width == 0 || height == 0 {
        return Err(ImageRefusal::Undecodable);
    }
    if u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS {
        return Err(ImageRefusal::TooManyPixels);
    }
    if decoded_bytes > MAX_IMAGE_DECODED_BYTES {
        return Err(ImageRefusal::TooLarge);
    }
    Ok(())
}

/// The most memory decoding the image `bytes` takes at once (spec §9.5), from its headers
/// ([`peak_of`]). An image whose header gives no size is refused: the decoder could find a
/// frame of any size behind it. What a session's budget counts while the image is fetched and
/// decoded.
pub fn peak_bytes(bytes: &[u8]) -> Result<u64, ImageRefusal> {
    let info = check_header(bytes)?;
    let (Some(width), Some(height)) = (info.width, info.height) else {
        return Err(ImageRefusal::Undecodable);
    };
    let pixels = u64::from(width) * u64::from(height);
    let decoded = match info.media_type {
        "image/png" => pixels.saturating_mul(png_pixel_bytes(bytes)),
        // A byte a component at most: grey, grey and alpha, RGB (also from YCbCr and CMYK).
        "image/jpeg" => {
            pixels.saturating_mul(jpeg_frame(bytes).map_or(4, |f| f.components.clamp(1, 4)))
        }
        _ => pixels.saturating_mul(4),
    };
    peak_of(info.media_type, width, height, decoded, bytes)
}

/// The most memory decoding `bytes` (of `media_type`) at `width` × `height` into `decoded`
/// bytes takes at once: the compressed bytes twice (the decoder reads its own copy), the pixels
/// decoded (a GIF's first frame as well as its screen, which may be smaller), the decoder's
/// working memory (a JPEG's planes, one per component, twice that progressive, the worst, four
/// components progressive, unless its frame header is the one at this size; a WebP's canvas and
/// frame), and the pixels kept. Refused over the quotas and over [`MAX_DECODE_PEAK`].
pub fn peak_of(
    media_type: &str,
    width: u32,
    height: u32,
    decoded: u64,
    bytes: &[u8],
) -> Result<u64, ImageRefusal> {
    let compressed = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let pixels = u64::from(width) * u64::from(height);
    let mut decoded = decoded;
    let working = match media_type {
        "image/jpeg" => {
            let (components, progressive) = match jpeg_frame(bytes) {
                Some(frame) if (frame.width, frame.height) == (width, height) => {
                    (frame.components, frame.progressive)
                }
                _ => (4, true),
            };
            let planes = components.max(1).saturating_mul(if progressive { 2 } else { 1 });
            pixels.saturating_mul(planes)
        }
        "image/gif" => {
            let frame = gif_first_frame(bytes).map_or(pixels, |(w, h)| u64::from(w) * u64::from(h));
            if frame > MAX_IMAGE_PIXELS {
                return Err(ImageRefusal::TooManyPixels);
            }
            decoded = decoded.max(frame.saturating_mul(4));
            frame.saturating_mul(4)
        }
        // An animated one: its canvas and its frame besides the output, 12 bytes a pixel in all.
        "image/webp" => pixels.saturating_mul(8),
        _ => 0,
    };
    if pixels > MAX_IMAGE_PIXELS {
        return Err(ImageRefusal::TooManyPixels);
    }
    if decoded > MAX_IMAGE_DECODED_BYTES {
        return Err(ImageRefusal::TooLarge);
    }
    let peak = compressed
        .saturating_mul(2)
        .saturating_add(decoded)
        .saturating_add(working)
        .saturating_add(DISPLAY_BYTES);
    if peak > MAX_DECODE_PEAK {
        return Err(ImageRefusal::TooCostly);
    }
    Ok(peak)
}

/// Bytes a PNG's pixel takes decoded, from its header's colour type and bit depth (8 when the
/// header cannot be read: the most).
fn png_pixel_bytes(bytes: &[u8]) -> u64 {
    let (Some(depth), Some(colour)) = (bytes.get(24), bytes.get(25)) else { return 8 };
    // A transparency chunk adds an alpha channel; a palette is expanded to RGBA.
    let channels = match colour {
        0 | 4 => 2,
        _ => 4,
    };
    channels * if *depth > 8 { 2 } else { 1 }
}

/// A JPEG's frame header.
struct JpegFrame {
    width: u32,
    height: u32,
    components: u64,
    progressive: bool,
}

/// A JPEG's size, component count, and whether it is progressive, from its first
/// start-of-frame segment.
fn jpeg_frame(bytes: &[u8]) -> Option<JpegFrame> {
    let mut at = 2usize;
    loop {
        while bytes.get(at) == Some(&0xFF) && bytes.get(at + 1) == Some(&0xFF) {
            at += 1;
        }
        if *bytes.get(at)? != 0xFF {
            return None;
        }
        let marker = *bytes.get(at + 1)?;
        match marker {
            0xC0..=0xCF if !matches!(marker, 0xC4 | 0xC8 | 0xCC) => {
                let side = |offset: usize| -> Option<u32> {
                    let pair = bytes.get(at + offset..at + offset + 2)?;
                    Some(u32::from(u16::from_be_bytes([pair[0], pair[1]])))
                };
                return Some(JpegFrame {
                    width: side(7)?,
                    height: side(5)?,
                    components: u64::from(*bytes.get(at + 9)?),
                    progressive: matches!(marker, 0xC2 | 0xC6 | 0xCA | 0xCE),
                });
            }
            0x01 | 0xD0..=0xD8 => at += 2,
            0xD9 | 0xDA => return None,
            _ => {
                let high = *bytes.get(at + 2)?;
                let low = *bytes.get(at + 3)?;
                let length = usize::from(u16::from_be_bytes([high, low]));
                if length < 2 {
                    return None;
                }
                at = at.checked_add(2 + length)?;
            }
        }
    }
}

/// The size of a GIF's first frame, from its first image descriptor.
fn gif_first_frame(bytes: &[u8]) -> Option<(u32, u32)> {
    let flags = *bytes.get(10)?;
    let mut at = 13usize;
    if flags & 0x80 != 0 {
        at = at.checked_add(3 << ((flags & 0x07) + 1))?;
    }
    loop {
        match *bytes.get(at)? {
            0x21 => {
                at = at.checked_add(2)?;
                loop {
                    let size = usize::from(*bytes.get(at)?);
                    at = at.checked_add(1 + size)?;
                    if size == 0 {
                        break;
                    }
                }
            }
            0x2C => {
                let side = |offset: usize| -> Option<u32> {
                    let pair = bytes.get(at + offset..at + offset + 2)?;
                    Some(u32::from(u16::from_le_bytes([pair[0], pair[1]])))
                };
                return Some((side(5)?, side(7)?));
            }
            _ => return None,
        }
    }
}

/// An image decoded for the window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedImage {
    /// Its width in pixels.
    pub width: u32,
    /// Its height in pixels.
    pub height: u32,
    /// What its decoder allocated for it: what it counts against its session's budget.
    pub decoded_bytes: u64,
    /// The width of [`Self::bgra`]: at most [`MAX_DISPLAY_SIDE`].
    pub display_width: u32,
    /// The height of [`Self::bgra`]: at most [`MAX_DISPLAY_SIDE`].
    pub display_height: u32,
    /// Its pixels at the display size, four bytes each in the order blue, green, red, alpha.
    pub bgra: Vec<u8>,
}

/// Decodes `bytes` within the quotas of spec §9.5 (module documentation). Call it off the
/// window's thread.
pub fn decode(bytes: &[u8]) -> Result<DecodedImage, ImageRefusal> {
    catch_unwind(AssertUnwindSafe(|| decode_unguarded(bytes)))
        .unwrap_or(Err(ImageRefusal::Undecodable))
}

fn decode_unguarded(bytes: &[u8]) -> Result<DecodedImage, ImageRefusal> {
    // The decoders' working memory is bounded from the headers before anything is decoded:
    // only PNG and GIF honour `max_alloc` themselves. The budget holds this much for it.
    let reserved = peak_bytes(bytes)?;
    let info = check_header(bytes)?;
    let format = match info.media_type {
        "image/png" => ImageFormat::Png,
        "image/jpeg" => ImageFormat::Jpeg,
        "image/gif" => ImageFormat::Gif,
        "image/webp" => ImageFormat::WebP,
        _ => return Err(ImageRefusal::NotAnImage),
    };
    let mut limits = Limits::default();
    limits.max_alloc = Some(MAX_IMAGE_DECODED_BYTES + DECODER_HEADROOM);
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits);
    let decoder = reader.into_decoder().map_err(|_| ImageRefusal::Undecodable)?;
    let (width, height) = decoder.dimensions();
    let decoded_bytes = decoder.total_bytes();
    check_decoded(width, height, decoded_bytes)?;
    // Again from what the decoder itself found, at the worst where it differs from the header
    // (a decoder that skips bytes the sniffer stopped at may find another frame): refused when
    // it would take more than the budget holds.
    if peak_of(info.media_type, width, height, decoded_bytes, bytes)? > reserved {
        return Err(ImageRefusal::Undecodable);
    }
    let image = DynamicImage::from_decoder(decoder).map_err(|error| match error {
        image::ImageError::Limits(_) => ImageRefusal::TooLarge,
        _ => ImageRefusal::Undecodable,
    })?;
    let shown = if width > MAX_DISPLAY_SIDE || height > MAX_DISPLAY_SIDE {
        image.thumbnail(MAX_DISPLAY_SIDE, MAX_DISPLAY_SIDE)
    } else {
        image
    };
    let mut pixels = shown.into_rgba8();
    let (display_width, display_height) = pixels.dimensions();
    for pixel in pixels.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    Ok(DecodedImage {
        width,
        height,
        decoded_bytes,
        display_width,
        display_height,
        bgra: pixels.into_raw(),
    })
}

/// The size an image is drawn at, in logical pixels: its own size, scaled down to fit
/// `max_width` and `max_height` (never up), at least one pixel each way.
#[must_use]
pub fn fit_size(width: u32, height: u32, max_width: f32, max_height: f32) -> (f32, f32) {
    let (w, h) = (width.max(1) as f32, height.max(1) as f32);
    let scale = (max_width.max(1.) / w).min(max_height.max(1.) / h).min(1.);
    ((w * scale).max(1.), (h * scale).max(1.))
}

/// One image a session's budget holds.
#[derive(Debug, Clone, Copy)]
struct Held {
    item: ImageKey,
    bytes: u64,
    /// The frame it was last in view.
    shown: u64,
}

/// What each kernel session's images take decoded (spec §9.5: at most
/// [`MAX_SESSION_IMAGE_BYTES`] per kernel session, *tunable*).
#[derive(Debug)]
pub struct ImageBudget {
    limit: u64,
    held: HashMap<KernelSessionId, Vec<Held>>,
}

impl Default for ImageBudget {
    fn default() -> Self {
        Self::new(MAX_SESSION_IMAGE_BYTES)
    }
}

impl ImageBudget {
    /// A budget of `limit` bytes per kernel session.
    #[must_use]
    pub fn new(limit: u64) -> Self {
        Self { limit, held: HashMap::new() }
    }

    /// What `session`'s images take now.
    #[must_use]
    pub fn used(&self, session: KernelSessionId) -> u64 {
        self.held.get(&session).map_or(0, |held| total(held.iter()))
    }

    /// Takes `bytes` for `item` of `session` (replacing what it held): first by evicting the
    /// session's images that are not in `in_view`, least recently shown first. Returns the
    /// images evicted, which the caller forgets; refused when even then there is no room.
    pub fn reserve(
        &mut self,
        session: KernelSessionId,
        item: ImageKey,
        bytes: u64,
        now: u64,
        in_view: &HashSet<ImageKey>,
    ) -> Result<Vec<ImageKey>, ImageRefusal> {
        if bytes > self.limit {
            return Err(ImageRefusal::OverSessionBudget);
        }
        let limit = self.limit;
        let held = self.held.entry(session).or_default();
        held.retain(|h| h.item != item);
        let used = total(held.iter());
        let in_sight = total(held.iter().filter(|h| in_view.contains(&h.item)));
        // Refused before anything is evicted: the images in view stay.
        if in_sight.saturating_add(bytes) > limit {
            return Err(ImageRefusal::OverSessionBudget);
        }
        let mut evicted = Vec::new();
        let mut used = used;
        held.sort_by_key(|h| h.shown);
        held.retain(|h| {
            if used.saturating_add(bytes) <= limit || in_view.contains(&h.item) {
                return true;
            }
            used = used.saturating_sub(h.bytes);
            evicted.push(h.item);
            false
        });
        held.push(Held { item, bytes, shown: now });
        Ok(evicted)
    }

    /// Records that `item` was in view in frame `now`.
    pub fn shown(&mut self, item: ImageKey, now: u64) {
        for held in self.held.values_mut() {
            if let Some(h) = held.iter_mut().find(|h| h.item == item) {
                h.shown = now;
            }
        }
    }

    /// Gives back what `item` took.
    pub fn release(&mut self, item: ImageKey) {
        for held in self.held.values_mut() {
            held.retain(|h| h.item != item);
        }
        self.held.retain(|_, held| !held.is_empty());
    }
}

/// The bytes the images `held` take together.
fn total<'a>(held: impl Iterator<Item = &'a Held>) -> u64 {
    held.map(|h| h.bytes).fold(0, u64::saturating_add)
}

#[cfg(test)]
mod tests {
    use image::{ImageBuffer, Rgba};
    use proptest::prelude::*;

    use super::*;

    /// A real image of `width` × `height` in `format`.
    fn encoded(width: u32, height: u32, format: ImageFormat) -> Vec<u8> {
        let pixels = ImageBuffer::from_fn(width, height, |x, y| {
            Rgba([u8::try_from(x % 256).unwrap(), u8::try_from(y % 256).unwrap(), 7, 255])
        });
        let image = match format {
            // JPEG has no alpha channel.
            ImageFormat::Jpeg => {
                DynamicImage::ImageRgb8(DynamicImage::ImageRgba8(pixels).to_rgb8())
            }
            _ => DynamicImage::ImageRgba8(pixels),
        };
        let mut bytes = Cursor::new(Vec::new());
        image.write_to(&mut bytes, format).unwrap();
        bytes.into_inner()
    }

    /// The first bytes of a PNG that says it is `width` × `height`.
    fn png_header(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
        bytes
    }

    #[test]
    fn real_images_decode_to_bgra_at_their_size() {
        for format in [ImageFormat::Png, ImageFormat::Gif, ImageFormat::Jpeg] {
            let decoded = decode(&encoded(64, 32, format)).unwrap();
            assert_eq!((decoded.width, decoded.height), (64, 32), "{format:?}");
            assert_eq!((decoded.display_width, decoded.display_height), (64, 32));
            assert_eq!(decoded.bgra.len(), 64 * 32 * 4);
        }
        let png = decode(&encoded(2, 1, ImageFormat::Png)).unwrap();
        // Pixel (1, 0) is red 1, green 0, blue 7: stored blue first.
        assert_eq!(&png.bgra[4..8], &[7, 0, 1, 255]);
    }

    #[test]
    fn a_large_image_is_kept_scaled_down() {
        let decoded = decode(&encoded(MAX_DISPLAY_SIDE + 100, 10, ImageFormat::Png)).unwrap();
        assert_eq!(decoded.width, MAX_DISPLAY_SIDE + 100);
        assert!(decoded.display_width <= MAX_DISPLAY_SIDE);
        assert_eq!(
            decoded.bgra.len(),
            decoded.display_width as usize * decoded.display_height as usize * 4
        );
    }

    #[test]
    fn the_format_comes_from_the_bytes() {
        assert_eq!(decode(b"<svg onload=alert(1)/>"), Err(ImageRefusal::NotAnImage));
        assert_eq!(decode(b"BM\0\0\0\0"), Err(ImageRefusal::NotAnImage), "BMP is no CROP format");
        let mut broken = encoded(8, 8, ImageFormat::Png);
        broken.truncate(40);
        assert_eq!(decode(&broken), Err(ImageRefusal::Undecodable));
    }

    /// Spec §9.5: more than 50 megapixels is refused from the header alone, before the rest is
    /// fetched, and again by the decoder; more than 100 MB decoded is refused before anything
    /// is allocated.
    #[test]
    fn images_over_the_quotas_are_refused() {
        assert_eq!(check_header(&png_header(10_000, 5_001)), Err(ImageRefusal::TooManyPixels));
        assert!(check_header(&png_header(10_000, 5_000)).is_ok());
        assert_eq!(decode(&png_header(10_000, 5_001)), Err(ImageRefusal::TooManyPixels));
        // 7,000 × 7,000 is 49 megapixels, but 196 MB as RGBA: refused before decoding.
        let header = png_header(7_000, 7_000);
        assert!(decode(&header).is_err());
        assert_eq!(check_decoded(7_000, 7_000, 196_000_000), Err(ImageRefusal::TooLarge));
        assert_eq!(check_decoded(10_000, 5_001, 1), Err(ImageRefusal::TooManyPixels));
        assert_eq!(check_decoded(0, 10, 0), Err(ImageRefusal::Undecodable));
        assert_eq!(check_decoded(5_000, 5_000, MAX_IMAGE_DECODED_BYTES), Ok(()));
        assert_eq!(peak_bytes(&header), Err(ImageRefusal::TooLarge));
        let small = png_header(10, 10);
        assert_eq!(peak_bytes(&small), Ok(2 * small.len() as u64 + 400 + DISPLAY_BYTES));
        assert_eq!(peak_bytes(b"\x89PNG\r\n\x1a\nnot an image"), Err(ImageRefusal::Undecodable));
    }

    /// The first bytes of a JPEG of `width` × `height` with `components` components, baseline
    /// or progressive.
    fn jpeg_header(width: u16, height: u16, components: u8, progressive: bool) -> Vec<u8> {
        let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0, 0];
        bytes.extend_from_slice(&[0xFF, if progressive { 0xC2 } else { 0xC0 }, 0x00, 0x11, 0x08]);
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.push(components);
        bytes
    }

    /// Review: a JPEG's and a WebP's decoders are not bounded by `max_alloc`; their working
    /// memory is counted from the headers, and an image whose decoding would take more than
    /// [`MAX_DECODE_PEAK`] at once is refused before it is decoded.
    #[test]
    fn decoders_working_memory_is_counted_from_the_headers() {
        // 5,000 × 5,000: 75 MB decoded as RGB.
        let baseline = peak_bytes(&jpeg_header(5_000, 5_000, 3, false)).unwrap();
        assert!(baseline >= 25_000_000 * 6, "{baseline}");
        assert_eq!(
            peak_bytes(&jpeg_header(5_000, 5_000, 4, true)),
            Err(ImageRefusal::TooCostly),
            "progressive CMYK: eight bytes a pixel of planes"
        );
        assert_eq!(decode(&jpeg_header(5_000, 5_000, 4, true)), Err(ImageRefusal::TooCostly));
        let grey = peak_bytes(&jpeg_header(1_000, 1_000, 1, false)).unwrap();
        assert!(grey < baseline);
        // Junk bytes before the frame header hide its size from the sniffer: refused; and a
        // decoder that skips them is checked at the worst (four components, progressive).
        let mut junk = jpeg_header(6_600, 5_000, 4, true);
        junk.insert(8, 0x00);
        assert_eq!(peak_bytes(&junk), Err(ImageRefusal::Undecodable));
        assert_eq!(
            peak_of("image/jpeg", 6_600, 5_000, 99_000_000, &junk),
            Err(ImageRefusal::TooCostly)
        );
        // A WebP counts 12 bytes a pixel: 24 megapixels is too costly.
        assert_eq!(
            peak_of("image/webp", 6_000, 4_000, 96_000_000, b""),
            Err(ImageRefusal::TooCostly)
        );
        assert!(peak_of("image/webp", 2_000, 2_000, 16_000_000, b"").is_ok());
    }

    /// Review: a GIF's screen may be smaller than its first frame; the frame counts.
    #[test]
    fn a_gif_is_counted_by_its_first_frame() {
        let gif = |frame_width: u16, frame_height: u16| {
            let mut bytes = b"GIF89a\x01\x00\x01\x00\x00\x00\x00".to_vec();
            // A graphic control extension, then the image descriptor.
            bytes.extend_from_slice(&[0x21, 0xF9, 0x04, 0, 0, 0, 0, 0x00]);
            bytes.extend_from_slice(&[0x2C, 0, 0, 0, 0]);
            bytes.extend_from_slice(&frame_width.to_le_bytes());
            bytes.extend_from_slice(&frame_height.to_le_bytes());
            bytes.push(0);
            bytes
        };
        assert_eq!(gif_first_frame(&gif(300, 200)), Some((300, 200)));
        let small = peak_bytes(&gif(1, 1)).unwrap();
        let large = peak_bytes(&gif(3_000, 3_000)).unwrap();
        assert!(large >= small + 9_000_000 * 4, "{small} {large}");
        assert_eq!(peak_bytes(&gif(65_535, 65_535)), Err(ImageRefusal::TooManyPixels));
    }

    #[test]
    fn images_fit_their_box_without_growing() {
        assert_eq!(fit_size(640, 480, 320., 1_000.), (320., 240.));
        assert_eq!(fit_size(10, 10, 320., 400.), (10., 10.));
        assert_eq!(fit_size(100, 1_000, 500., 100.), (10., 100.));
        assert_eq!(fit_size(0, 0, 0., 0.), (1., 1.));
    }

    /// Spec §9.5: a kernel session's images take at most its budget; a new one evicts those
    /// out of view, least recently shown first, and is refused while those in view fill it.
    #[test]
    fn the_session_budget_evicts_out_of_view_images_first() {
        let session = KernelSessionId::new();
        let other = KernelSessionId::new();
        let mut budget = ImageBudget::new(100);
        let key = || (7u64, ItemId::new());
        let (a, b, c, d) = (key(), key(), key(), key());
        let none = HashSet::new();
        assert_eq!(budget.reserve(session, a, 40, 1, &none), Ok(vec![]));
        assert_eq!(budget.reserve(session, b, 40, 2, &none), Ok(vec![]));
        assert_eq!(budget.reserve(other, d, 90, 2, &none), Ok(vec![]), "per session");
        budget.shown(a, 5);
        // 40 more: b was shown longest ago.
        assert_eq!(budget.reserve(session, c, 40, 6, &none), Ok(vec![b]));
        assert_eq!(budget.used(session), 80);
        // With a and c in view, nothing can make room for 40 more.
        let in_view: HashSet<ImageKey> = [a, c].into_iter().collect();
        assert_eq!(
            budget.reserve(session, b, 40, 7, &in_view),
            Err(ImageRefusal::OverSessionBudget)
        );
        assert_eq!(budget.used(session), 80, "a refusal evicts nothing");
        assert_eq!(budget.reserve(session, b, 101, 7, &none), Err(ImageRefusal::OverSessionBudget));
        budget.release(a);
        assert_eq!(budget.used(session), 40);
        assert_eq!(budget.reserve(session, b, 60, 8, &in_view), Ok(vec![]));
        assert_eq!(budget.used(session), 100);
        assert_eq!(budget.used(other), 90);
    }

    proptest! {
        /// Random image headers and sizes against the limits: nothing panics, and nothing over
        /// a quota is decoded.
        #[test]
        fn random_headers_never_panic(
            prefix in 0usize..5,
            width in any::<u32>(),
            height in any::<u32>(),
            tail in proptest::collection::vec(any::<u8>(), 0..96),
        ) {
            let mut bytes = match prefix {
                0 => png_header(width, height),
                1 => {
                    let mut gif = b"GIF89a".to_vec();
                    gif.extend_from_slice(&width.to_le_bytes()[..2]);
                    gif.extend_from_slice(&height.to_le_bytes()[..2]);
                    gif
                }
                2 => vec![0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x11, 0x08],
                3 => b"RIFF\0\0\0\0WEBPVP8X\x0a\0\0\0\0\0\0\0".to_vec(),
                _ => Vec::new(),
            };
            bytes.extend_from_slice(&tail);
            if let Ok(peak) = peak_bytes(&bytes) {
                prop_assert!(peak <= MAX_DECODE_PEAK);
            }
            if let Ok(decoded) = decode(&bytes) {
                prop_assert!(
                    u64::from(decoded.width) * u64::from(decoded.height) <= MAX_IMAGE_PIXELS
                );
                prop_assert!(decoded.decoded_bytes <= MAX_IMAGE_DECODED_BYTES);
                prop_assert!(decoded.display_width <= MAX_DISPLAY_SIDE);
            }
        }
    }
}

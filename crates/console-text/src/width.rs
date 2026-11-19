//! Cell widths and grapheme clusters (spec §8.2, §5.7).

use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation as _;
use unicode_width::UnicodeWidthStr as _;

/// One grapheme cluster of a text and the cells it occupies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cluster<'a> {
    /// Byte range of the cluster in the text.
    pub bytes: Range<usize>,
    /// Number of cells the cluster occupies: 0, 1, or 2 (see [`cluster_cells`]).
    pub cells: u16,
    /// The cluster itself.
    pub text: &'a str,
}

/// Number of cells an extended grapheme cluster occupies: 0, 1, or 2.
///
/// The width comes from the Unicode East Asian Width and emoji-presentation data
/// (`unicode-width`), measured over the whole cluster: CJK ideographs, emoji, and emoji
/// sequences joined by ZWJ are wide (2); a base character with combining marks is as wide as
/// its base; ambiguous-width characters are narrow (1).
///
/// A cluster of zero width takes no cell, as in the emulator: a zero-width space, a joiner, or
/// a combining mark with nothing to attach to. Elsewhere such characters are part of the
/// cluster before them and add nothing.
#[must_use]
pub fn cluster_cells(cluster: &str) -> u16 {
    match cluster.width() {
        0 => 0,
        1 => 1,
        _ => 2,
    }
}

/// Splits `text` into extended grapheme clusters, each with its width. Clusters keep their
/// logical order; right-to-left text is not reordered.
pub fn clusters(text: &str) -> impl Iterator<Item = Cluster<'_>> {
    text.grapheme_indices(true).map(|(start, cluster)| Cluster {
        bytes: start..start + cluster.len(),
        cells: cluster_cells(cluster),
        text: cluster,
    })
}

/// Width of `text` in cells: the sum of its clusters' widths. O(1) per byte for ASCII text.
#[must_use]
pub fn text_cells(text: &str) -> u64 {
    if text.is_ascii() {
        return text.len() as u64;
    }
    clusters(text).map(|c| u64::from(c.cells)).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_is_one_cell_per_character() {
        assert_eq!(text_cells("hello"), 5);
        assert_eq!(text_cells(""), 0);
    }

    #[test]
    fn cjk_and_emoji_are_two_cells() {
        assert_eq!(text_cells("日本語"), 6);
        assert_eq!(text_cells("🙂"), 2);
        assert_eq!(text_cells("한글"), 4);
        assert_eq!(text_cells("ＡＢ"), 4);
    }

    #[test]
    fn combining_marks_stay_with_their_base() {
        let text = "e\u{301}";
        assert_eq!(clusters(text).count(), 1);
        assert_eq!(text_cells(text), 1);
        assert_eq!(text_cells("日\u{301}"), 2);
    }

    #[test]
    fn a_zwj_sequence_is_one_wide_cluster() {
        let family = "👨\u{200d}👩\u{200d}👧";
        assert_eq!(clusters(family).count(), 1);
        assert_eq!(text_cells(family), 2);
    }

    #[test]
    fn a_lone_zero_width_cluster_takes_no_cell() {
        for lone in ["\u{200b}", "\u{feff}", "\u{301}", "\u{200d}", "\u{200c}"] {
            assert_eq!(cluster_cells(lone), 0, "{lone:?}");
        }
        assert_eq!(text_cells("a\u{200b}b"), 2);
    }

    #[test]
    fn cluster_byte_ranges_tile_the_text() {
        let text = "a日e\u{301}🙂b";
        let mut next = 0;
        for cluster in clusters(text) {
            assert_eq!(cluster.bytes.start, next);
            assert_eq!(&text[cluster.bytes.clone()], cluster.text);
            next = cluster.bytes.end;
        }
        assert_eq!(next, text.len());
    }
}

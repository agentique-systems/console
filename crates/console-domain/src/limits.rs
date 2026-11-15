//! Size limits shared by every component (spec §12.2 "Limits", §7.2, §10.3).
//!
//! Every value that crosses a process boundary is bounded, so that no peer and no program
//! output can make a receiver allocate without limit (spec §10.3 "Binary or pathological output
//! never causes unbounded allocation"). Values marked *tunable* are starting values (spec
//! "Conventions"), not part of the wire format: a receiver enforces its own.

/// Longest terminal title, in characters (spec §12.2 "titles 1,024 characters", §5.6 OSC 0/2).
/// Also the limit for the names of workspaces, views, surfaces, and profiles.
pub const MAX_TITLE_CHARS: usize = 1024;

/// Largest in-band kernel marker payload, in bytes (spec §12.2 "marker payloads 4 KiB").
pub const MAX_MARKER_PAYLOAD_BYTES: usize = 4 * 1024;

/// Largest OSC string the marker scanner accepts, in bytes (spec §12.2 "OSC strings 1 MiB").
pub const MAX_OSC_BYTES: usize = 1024 * 1024;

/// Largest text of one output line segment or one live-screen row, in UTF-8 bytes *(tunable)*.
///
/// A logical line longer than this is carried as several segments, each but the last marked
/// as continued, so no byte is lost and every line fits a frame (spec §7.2, §10.3). A live
/// screen row is never longer in practice; a pathological one is cut at a character boundary
/// for display only.
pub const MAX_TEXT_BYTES: usize = 16 * 1024;

/// Most hyperlink annotations on one line segment or screen row *(tunable)*. Further OSC 8
/// links on the same segment keep their text and lose the annotation (spec §3.8).
pub const MAX_LINKS_PER_LINE: usize = 32;

/// Longest hyperlink target kept as an annotation, in bytes *(tunable)*. A longer OSC 8 target
/// keeps its text and loses the annotation (spec §3.8, §12.2).
pub const MAX_LINK_URI_BYTES: usize = 8 * 1024;

/// Largest command text, cell draft, run text, Markdown source, or pane input draft, in bytes
/// *(tunable)*. Bounds every document metadata record so that it fits one frame (spec §7.2).
pub const MAX_CELL_TEXT_BYTES: usize = 256 * 1024;

/// Smallest terminal width a kernel session is given, in columns (spec §3.9 "minimum of
/// 20 columns × 4 rows", §7.6 "clamped to the minimum pane size").
pub const MIN_TERMINAL_COLS: u16 = 20;

/// Smallest terminal height a kernel session is given, in rows (spec §3.9, §7.6).
pub const MIN_TERMINAL_ROWS: u16 = 4;

/// Largest terminal width, in columns *(tunable)*. Bounds the emulator's grid (spec §10.3).
pub const MAX_TERMINAL_COLS: u16 = 1000;

/// Largest terminal height, in rows *(tunable)*. Bounds the emulator's grid (spec §10.3).
pub const MAX_TERMINAL_ROWS: u16 = 500;

/// True when `text` contains a C0 or C1 control character or DEL.
///
/// Text that reaches a client for display (output, titles, names, link targets) never carries
/// control characters: the emulator has already interpreted them, and a stray one could act on
/// whatever later displays or copies the text (spec §12.1 "Terminal output: untrusted").
#[must_use]
pub fn has_control_chars(text: &str) -> bool {
    text.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_limits_have_their_spec_values() {
        assert_eq!(MAX_TITLE_CHARS, 1024);
        assert_eq!(MAX_MARKER_PAYLOAD_BYTES, 4096);
        assert_eq!(MAX_OSC_BYTES, 1 << 20);
        assert_eq!((MIN_TERMINAL_COLS, MIN_TERMINAL_ROWS), (20, 4));
    }

    #[test]
    fn control_characters_are_detected() {
        assert!(!has_control_chars("plain text, émoji 😀, 中文"));
        for bad in ["a\u{1b}[31m", "tab\t", "nl\n", "del\u{7f}", "c1\u{9b}"] {
            assert!(has_control_chars(bad), "{bad:?}");
        }
    }
}

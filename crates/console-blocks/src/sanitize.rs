//! Marker payload hygiene (spec §5.4 rule 5, ADR-021 §4): length limit and control-character
//! stripping.
//!
//! Payloads arrive as `String`, so they are already valid UTF-8; the scanner upstream does
//! the UTF-8 validation the rule also asks for.

/// Which control characters a payload may keep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Controls {
    /// None: a path has no use for them.
    StripAll,
    /// Line feed and tab stay, and CR LF becomes LF, so multi-line commands stay readable
    /// and tokens do not fuse (ADR-021 §4).
    KeepLineFeedAndTab,
}

/// A payload after cleaning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Clean {
    /// The kept text, at most the byte limit.
    pub text: String,
    /// At least one control character was removed (a CR that was part of CR LF does not
    /// count: the line break is still there).
    pub stripped: bool,
    /// The text was cut at the byte limit.
    pub truncated: bool,
}

/// Removes control characters (Unicode category Cc: C0, DEL, and C1) as `controls` says and
/// keeps at most `max_bytes` bytes of what remains, cutting at a character boundary.
///
/// Work is bounded by the limit plus the control characters skipped on the way: scanning
/// stops at the first character that does not fit.
pub(crate) fn clean(raw: &str, max_bytes: usize, controls: Controls) -> Clean {
    let mut text = String::with_capacity(raw.len().min(max_bytes));
    let mut stripped = false;
    let mut truncated = false;
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_control() {
            let keep = controls == Controls::KeepLineFeedAndTab && matches!(c, '\n' | '\t');
            if !keep {
                let crlf = controls == Controls::KeepLineFeedAndTab
                    && c == '\r'
                    && chars.peek() == Some(&'\n');
                stripped |= !crlf;
                continue;
            }
        }
        if text.len() + c.len_utf8() > max_bytes {
            truncated = true;
            break;
        }
        text.push(c);
    }
    Clean { text, stripped, truncated }
}

#[cfg(test)]
mod tests {
    use super::Controls::{KeepLineFeedAndTab, StripAll};
    use super::*;

    #[test]
    fn plain_text_passes_through_unchanged() {
        for controls in [StripAll, KeepLineFeedAndTab] {
            let c = clean("cargo test -p console-blocks", 4096, controls);
            assert_eq!(c.text, "cargo test -p console-blocks");
            assert!(!c.stripped && !c.truncated);
        }
    }

    #[test]
    fn c0_del_and_c1_controls_are_removed() {
        let c = clean("a\x1b[31mb\x07c\x00d\x7fe\u{9b}f\r\ng\th", 4096, StripAll);
        assert_eq!(c.text, "a[31mbcdefgh");
        assert!(c.stripped);
        assert!(!c.truncated);
    }

    #[test]
    fn command_text_keeps_line_feeds_and_tabs() {
        // ADR-021 §4: multi-line commands stay readable and tokens do not fuse.
        let c = clean("for f in *; do\n\techo $f\ndone", 4096, KeepLineFeedAndTab);
        assert_eq!(c.text, "for f in *; do\n\techo $f\ndone");
        assert!(!c.stripped && !c.truncated);
    }

    #[test]
    fn crlf_becomes_lf_without_counting_as_a_loss() {
        let c = clean("Get-ChildItem |\r\n  Sort-Object Name\r\n", 4096, KeepLineFeedAndTab);
        assert_eq!(c.text, "Get-ChildItem |\n  Sort-Object Name\n");
        assert!(!c.stripped);
    }

    #[test]
    fn other_controls_are_stripped_from_command_text() {
        // A lone CR, ESC, BEL, NUL, DEL, and C1 controls all go.
        let c = clean("a\rb\x1b[2Jc\x07\x00\x7f\u{9b}d\n", 4096, KeepLineFeedAndTab);
        assert_eq!(c.text, "ab[2Jcd\n");
        assert!(c.stripped);
    }

    #[test]
    fn text_at_the_limit_is_kept_and_one_byte_more_is_cut() {
        let exact = "x".repeat(16);
        let c = clean(&exact, 16, StripAll);
        assert_eq!(c.text, exact);
        assert!(!c.truncated);

        let over = "x".repeat(17);
        let c = clean(&over, 16, StripAll);
        assert_eq!(c.text, exact);
        assert!(c.truncated);
    }

    #[test]
    fn truncation_never_splits_a_character() {
        // Each 'é' is two bytes; a limit of 5 keeps two of them (4 bytes), not 2.5.
        let c = clean("ééé", 5, KeepLineFeedAndTab);
        assert_eq!(c.text, "éé");
        assert!(c.truncated);
        // A four-byte character that does not fit is dropped whole.
        let c = clean("ab\u{1F600}", 5, StripAll);
        assert_eq!(c.text, "ab");
        assert!(c.truncated);
    }

    #[test]
    fn trailing_controls_after_a_full_buffer_do_not_count_as_truncation() {
        let c = clean("abcd\x07", 4, KeepLineFeedAndTab);
        assert_eq!(c.text, "abcd");
        assert!(c.stripped);
        assert!(!c.truncated);
    }

    #[test]
    fn a_zero_limit_keeps_nothing() {
        let c = clean("abc", 0, StripAll);
        assert_eq!(c.text, "");
        assert!(c.truncated);
    }
}

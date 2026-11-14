//! Marker payload hygiene (spec §5.4 rule 5): length limit and control-character stripping.
//!
//! Payloads arrive as `String`, so they are already valid UTF-8; the scanner upstream does
//! the UTF-8 validation the rule also asks for.

/// A payload after cleaning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Clean {
    /// The kept text: no control characters, at most the byte limit.
    pub text: String,
    /// At least one control character was removed.
    pub stripped: bool,
    /// The text was cut at the byte limit.
    pub truncated: bool,
}

/// Removes every control character (Unicode category Cc: C0, DEL, and C1) and keeps at most
/// `max_bytes` bytes of what remains, cutting at a character boundary.
///
/// Work is bounded by the limit plus the control characters skipped on the way: scanning
/// stops at the first character that does not fit.
pub(crate) fn clean(raw: &str, max_bytes: usize) -> Clean {
    let mut text = String::with_capacity(raw.len().min(max_bytes));
    let mut stripped = false;
    let mut truncated = false;
    for c in raw.chars() {
        if c.is_control() {
            stripped = true;
            continue;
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
    use super::*;

    #[test]
    fn plain_text_passes_through_unchanged() {
        let c = clean("cargo test -p console-blocks", 4096);
        assert_eq!(c.text, "cargo test -p console-blocks");
        assert!(!c.stripped && !c.truncated);
    }

    #[test]
    fn c0_del_and_c1_controls_are_removed() {
        let c = clean("a\x1b[31mb\x07c\x00d\x7fe\u{9b}f\r\ng\th", 4096);
        assert_eq!(c.text, "a[31mbcdefgh");
        assert!(c.stripped);
        assert!(!c.truncated);
    }

    #[test]
    fn text_at_the_limit_is_kept_and_one_byte_more_is_cut() {
        let exact = "x".repeat(16);
        let c = clean(&exact, 16);
        assert_eq!(c.text, exact);
        assert!(!c.truncated);

        let over = "x".repeat(17);
        let c = clean(&over, 16);
        assert_eq!(c.text, exact);
        assert!(c.truncated);
    }

    #[test]
    fn truncation_never_splits_a_character() {
        // Each 'é' is two bytes; a limit of 5 keeps two of them (4 bytes), not 2.5.
        let c = clean("ééé", 5);
        assert_eq!(c.text, "éé");
        assert!(c.truncated);
        // A four-byte character that does not fit is dropped whole.
        let c = clean("ab\u{1F600}", 5);
        assert_eq!(c.text, "ab");
        assert!(c.truncated);
    }

    #[test]
    fn trailing_controls_after_a_full_buffer_do_not_count_as_truncation() {
        let c = clean("abcd\n", 4);
        assert_eq!(c.text, "abcd");
        assert!(c.stripped);
        assert!(!c.truncated);
    }

    #[test]
    fn a_zero_limit_keeps_nothing() {
        let c = clean("abc", 0);
        assert_eq!(c.text, "");
        assert!(c.truncated);
    }
}

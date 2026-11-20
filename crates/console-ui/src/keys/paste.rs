//! A paste into a live cell becomes C-2.0 paste parts (spec §4.6, §12.2): each part's text is
//! at most [`PASTE_PART_MAX_BYTES`], so that a part's input frame stays within the stream frame
//! target and a large paste never holds up the connection. Sanitizing, line endings, and
//! bracketed-paste markers are the session host's, over the whole paste.

use console_domain::input::PastePart;
use console_protocol::STREAM_FRAME_TARGET_LEN;

/// Largest text of one paste part, in bytes: the stream frame target less room for the input
/// request around it (stream, counter, run, and field tags take well under 1 KiB).
pub const PASTE_PART_MAX_BYTES: usize = STREAM_FRAME_TARGET_LEN - 1024;

/// The parts of a paste of `text`, split at character boundaries; none for empty text.
#[must_use]
pub fn paste_parts(text: &str) -> Vec<PastePart> {
    let mut parts = Vec::with_capacity(text.len() / PASTE_PART_MAX_BYTES + 1);
    let mut rest = text;
    while !rest.is_empty() {
        let mut end = rest.len().min(PASTE_PART_MAX_BYTES);
        while !rest.is_char_boundary(end) {
            end -= 1;
        }
        let (part, tail) = rest.split_at(end);
        parts.push(PastePart {
            text: part.to_owned(),
            first: parts.is_empty(),
            last: tail.is_empty(),
        });
        rest = tail;
    }
    parts
}

/// True when pasting `text` into a program needs the user's confirmation (spec §12.2): it has
/// a line break and the program did not turn on bracketed paste, so each line would run as it
/// arrives.
#[must_use]
pub fn needs_confirmation(text: &str, bracketed_paste: bool) -> bool {
    !bracketed_paste && text.contains(['\r', '\n'])
}

#[cfg(test)]
mod tests {
    use console_domain::input::InputEvent;

    use super::*;

    #[test]
    fn a_small_paste_is_one_part() {
        assert_eq!(
            paste_parts("echo hi\n"),
            vec![PastePart { text: "echo hi\n".into(), first: true, last: true }]
        );
        assert!(paste_parts("").is_empty());
    }

    #[test]
    fn a_large_paste_is_split_at_character_boundaries_and_keeps_every_byte() {
        let text = "日".repeat(PASTE_PART_MAX_BYTES);
        let parts = paste_parts(&text);
        assert!(parts.len() >= 3);
        assert!(parts[0].first && !parts[0].last);
        assert!(parts.last().is_some_and(|part| part.last && !part.first));
        assert!(parts.iter().all(|part| part.text.len() <= PASTE_PART_MAX_BYTES));
        assert_eq!(parts.iter().map(|part| part.text.as_str()).collect::<String>(), text);
        for part in parts {
            assert_eq!(InputEvent::Paste(part).validate(), Ok(()));
        }
    }

    #[test]
    fn several_lines_without_bracketed_paste_need_confirmation() {
        assert!(needs_confirmation("ls\nrm -rf x", false));
        assert!(!needs_confirmation("ls\nrm -rf x", true));
        assert!(needs_confirmation("ls\n", false));
        assert!(!needs_confirmation("ls", false));
    }
}

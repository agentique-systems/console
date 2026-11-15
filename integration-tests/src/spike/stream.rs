//! The raw output of a session, as its reader got it (spec §5.3 "ConPTY caveat", §14.3
//! Spike E part 1): where an escape sequence arrived relative to the text written around it,
//! and a printable form for evidence.
//!
//! The stream carries the secrets of the verified channel in clear (ADR-008: the start-up
//! token in the hello, the session nonce in every OSC 7711). Nothing here returns them:
//! [`printable`] replaces every secret-sized run of hex digits inside an OSC 7711 before a
//! byte is shown (STATUS F-41).

use std::fmt;

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;

/// How one escape sequence arrived, judged against the text that was written directly
/// before and after it in one write (the scale of ADR-015).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Arrival {
    /// Byte-identical and exactly between its two text markers.
    Exact,
    /// Byte-identical, but ahead of the text written before it.
    Early,
    /// Byte-identical, but behind the text written after it.
    Late,
    /// Byte-identical and between its text markers, with other bytes next to it.
    Displaced,
    /// Not byte-identical anywhere in the window.
    Lost,
    /// The text markers themselves did not arrive, so nothing can be said.
    NoText,
}

impl Arrival {
    /// Whether the sequence is where the program wrote it (spec §5.3: "markers are applied
    /// at their exact byte position").
    pub fn is_exact(self) -> bool {
        self == Arrival::Exact
    }
}

impl fmt::Display for Arrival {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Arrival::Exact => "exact",
            Arrival::Early => "early",
            Arrival::Late => "late",
            Arrival::Displaced => "displaced",
            Arrival::Lost => "lost",
            Arrival::NoText => "no text",
        })
    }
}

/// The first position of `needle` in `haystack` at or after `from`.
pub fn find(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from > haystack.len() {
        return None;
    }
    haystack[from..].windows(needle.len()).position(|window| window == needle).map(|at| at + from)
}

/// Judges one sequence that a program wrote as `before`, `sequence`, `after` in one piece.
/// `window` is the part of the stream the write can have reached.
///
/// The text markers are searched from the end of the window backwards for `after`, so that
/// the echo of the typed command line (which contains the same text, but not the control
/// bytes) is not taken for the program's output.
pub fn classify(window: &[u8], before: &[u8], sequence: &[u8], after: &[u8]) -> Arrival {
    let whole = [before, sequence, after].concat();
    if find(window, &whole, 0).is_some() {
        return Arrival::Exact;
    }
    // The program's own text: the last `before` that an `after` follows.
    let mut text = None;
    let mut from = 0;
    while let Some(start) = find(window, before, from) {
        if let Some(end) = find(window, after, start + before.len()) {
            text = Some((start, end));
        }
        from = start + 1;
    }
    let Some((start, end)) = text else { return Arrival::NoText };
    let mut places = Vec::new();
    let mut from = 0;
    while let Some(at) = find(window, sequence, from) {
        places.push(at);
        from = at + 1;
    }
    if places.is_empty() {
        Arrival::Lost
    } else if places.iter().any(|at| *at >= start + before.len() && *at < end) {
        Arrival::Displaced
    } else if places.iter().any(|at| *at < start) {
        Arrival::Early
    } else {
        Arrival::Late
    }
}

/// One operating system command (`ESC ] number ; payload` up to `BEL` or `ESC \`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Osc {
    /// Offset of the `ESC`.
    pub start: usize,
    /// Offset just behind the terminator.
    pub end: usize,
    /// The number before the first `;`, if it is one.
    pub number: Option<u32>,
    /// Offset of the payload (behind the first `;`), or of the terminator when there is none.
    pub payload: usize,
    /// Offset of the terminator.
    pub terminator: usize,
}

/// Every complete OSC in `bytes`, in order. An OSC ends at `BEL` or `ESC \` only, never at a
/// raw `0x9C`, which is a continuation byte of UTF-8 text (STATUS F-45).
pub fn oscs(bytes: &[u8]) -> Vec<Osc> {
    let mut found = Vec::new();
    let mut at = 0;
    while at + 1 < bytes.len() {
        if !(bytes[at] == ESC && bytes[at + 1] == b']') {
            at += 1;
            continue;
        }
        let body = at + 2;
        let mut end = body;
        let terminator = loop {
            match bytes.get(end) {
                None => break None,
                Some(&BEL) => break Some((end, end + 1)),
                Some(&ESC) if bytes.get(end + 1) == Some(&b'\\') => break Some((end, end + 2)),
                // Another escape inside the string: the string was cut off.
                Some(&ESC) => break None,
                Some(_) => end += 1,
            }
        };
        let Some((terminator, end)) = terminator else {
            at = body;
            continue;
        };
        let separator = bytes[body..terminator].iter().position(|byte| *byte == b';');
        let digits = &bytes[body..separator.map_or(terminator, |offset| body + offset)];
        let number = std::str::from_utf8(digits).ok().and_then(|digits| digits.parse().ok());
        let payload = separator.map_or(terminator, |offset| body + offset + 1);
        found.push(Osc { start: at, end, number, payload, terminator });
        at = end;
    }
    found
}

/// Length of a secret of the verified channel: 128 bits as hex digits (ADR-008).
const SECRET_LEN: usize = 32;

/// The text that starts the payload of the verified channel's sequences.
const VERIFIED_PREFIX: &[u8] = b"7711;";

/// Every secret-sized run of hex digits that follows `7711;` before the string ends. The
/// search does not need a well-formed sequence: a pseudoterminal that drops the introducer
/// or cuts the string (the in-box ConPTY does both to other strings) still leaves the text.
fn secrets(bytes: &[u8]) -> Vec<&[u8]> {
    let mut found: Vec<&[u8]> = Vec::new();
    let mut from = 0;
    while let Some(prefix) = find(bytes, VERIFIED_PREFIX, from) {
        let mut at = prefix + VERIFIED_PREFIX.len();
        while at < bytes.len() && !matches!(bytes[at], ESC | BEL | b'\r' | b'\n') {
            let run = bytes[at..].iter().take_while(|byte| byte.is_ascii_hexdigit()).count();
            if run >= SECRET_LEN {
                let secret = &bytes[at..at + run];
                if !found.contains(&secret) {
                    found.push(secret);
                }
            }
            // Shorter runs and everything else are data: verbs, levels, base64 text.
            at += run.max(1);
        }
        from = prefix + 1;
    }
    found
}

/// `bytes` with every occurrence of `needle` replaced by `with`. An empty needle changes
/// nothing.
pub fn replace_all(bytes: &[u8], needle: &[u8], with: &[u8]) -> Vec<u8> {
    if needle.is_empty() {
        return bytes.to_vec();
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while let Some(found) = find(bytes, needle, at) {
        out.extend_from_slice(&bytes[at..found]);
        out.extend_from_slice(with);
        at = found + needle.len();
    }
    out.extend_from_slice(&bytes[at..]);
    out
}

/// `bytes` with the secrets of the verified channel replaced by `<secret>`, wherever they
/// occur: the start-up token and the session nonce are never shown (STATUS F-41).
pub fn redact(bytes: &[u8]) -> Vec<u8> {
    let secrets = secrets(bytes);
    if secrets.is_empty() {
        return bytes.to_vec();
    }
    let mut clean = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        match secrets.iter().find(|secret| bytes[at..].starts_with(secret)) {
            Some(secret) => {
                clean.extend_from_slice(b"<secret>");
                at += secret.len();
            }
            None => {
                clean.push(bytes[at]);
                at += 1;
            }
        }
    }
    clean
}

/// `bytes` as one line of text for evidence: control bytes as escapes (`\e`, `\a`, `\r`,
/// `\n`, `\xNN`), valid UTF-8 as it is, and no secret of the verified channel ([`redact`]).
pub fn printable(bytes: &[u8]) -> String {
    escaped(&redact(bytes))
}

/// The escaped form of bytes that hold no secret any more.
fn escaped(clean: &[u8]) -> String {
    let mut text = String::with_capacity(clean.len() + clean.len() / 4);
    for chunk in clean.utf8_chunks() {
        for character in chunk.valid().chars() {
            match character {
                '\x1b' => text.push_str("\\e"),
                '\x07' => text.push_str("\\a"),
                '\r' => text.push_str("\\r"),
                '\n' => text.push_str("\\n"),
                '\t' => text.push_str("\\t"),
                '\\' => text.push_str("\\\\"),
                control if control.is_control() => {
                    text.push_str(&format!("\\x{:02x}", u32::from(control)));
                }
                other => text.push(other),
            }
        }
        for byte in chunk.invalid() {
            text.push_str(&format!("\\x{byte:02x}"));
        }
    }
    text
}

/// The first `max` bytes of `part` in [`printable`] form. `part` is a piece of `whole` (the
/// whole stream), which may end inside a secret: the secrets are found in `whole`, every
/// prefix of one of them is redacted where `part` ends, and only then is the text cut.
pub fn printable_head(part: &[u8], whole: &[u8], max: usize) -> String {
    let secrets = secrets(whole);
    let mut clean = Vec::with_capacity(part.len());
    let mut at = 0;
    while at < part.len() {
        let rest = &part[at..];
        // A whole secret, or the start of one that the end of `part` cuts off.
        let hit = secrets.iter().find_map(|secret| {
            if rest.starts_with(secret) {
                Some(secret.len())
            } else if rest.len() < secret.len() && rest.len() >= 4 && secret.starts_with(rest) {
                Some(rest.len())
            } else {
                None
            }
        });
        match hit {
            Some(len) => {
                clean.extend_from_slice(b"<secret>");
                at += len;
            }
            None => {
                clean.push(part[at]);
                at += 1;
            }
        }
    }
    // Hex digits right after an OSC 7711 introducer are never shown, whole or not.
    let mut shown = redact(&clean);
    if let Some(prefix) = find(&shown, VERIFIED_PREFIX, 0).map(|at| at + VERIFIED_PREFIX.len()) {
        let mut from = prefix;
        while let Some(start) = (from <= shown.len()).then_some(from) {
            let run = shown[start..].iter().take_while(|byte| byte.is_ascii_hexdigit()).count();
            if run > 0 {
                shown.splice(start..start + run, b"<secret>".iter().copied());
            }
            match find(&shown, VERIFIED_PREFIX, start + 1) {
                Some(next) => from = next + VERIFIED_PREFIX.len(),
                None => break,
            }
        }
    }
    let cut = shown.len().min(max);
    let mut text = escaped(&shown[..cut]);
    if cut < shown.len() {
        text.push_str(&format!(" ({} more bytes)", shown.len() - cut));
    }
    text
}

/// The last `max` bytes of `bytes` in [`printable`] form, with a note of how much was left
/// out. The whole stream is redacted before it is cut, so that a cut inside an OSC 7711
/// cannot show part of a secret.
pub fn printable_tail(bytes: &[u8], max: usize) -> String {
    let clean = redact(bytes);
    if clean.len() <= max {
        return escaped(&clean);
    }
    let mut from = clean.len() - max;
    // Start at an escape if one is close, so that the evidence begins with a whole sequence.
    if let Some(offset) = clean[from..].iter().take(64).position(|byte| *byte == ESC) {
        from += offset;
    }
    format!("({from} earlier bytes not shown) {}", escaped(&clean[from..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sequence_is_judged_against_its_text() {
        let seq = b"\x1b]133;A\x07";
        let judge = |stream: &[u8]| classify(stream, b"[[a:", seq, b":a]]");
        assert_eq!(judge(b"x[[a:\x1b]133;A\x07:a]]y"), Arrival::Exact);
        assert_eq!(judge(b"\x1b]133;A\x07x[[a::a]]y"), Arrival::Early);
        assert_eq!(judge(b"x[[a::a]]y\x1b]133;A\x07"), Arrival::Late);
        assert_eq!(judge(b"x[[a:\x1b[6n\x1b]133;A\x07:a]]y"), Arrival::Displaced);
        assert_eq!(judge(b"x[[a::a]]y"), Arrival::Lost);
        assert_eq!(judge(b"x[[a:\x1b]133;B\x07:a]]y"), Arrival::Lost);
        assert_eq!(judge(b"nothing"), Arrival::NoText);
        // The echo of the typed line has the text but not the sequence; the program's output
        // comes later and is the one that counts.
        assert_eq!(
            judge(b"printf '[[a:\\033]133;A\\a:a]]'\r\n\x1b]133;A\x07[[a::a]]\r\n"),
            Arrival::Early
        );
    }

    #[test]
    fn an_osc_ends_at_bel_or_st_and_never_at_a_utf8_byte() {
        // U+672C is E6 9C AC: its second byte is the 8-bit string terminator.
        let stream = "a\x1b]9;9;C:\\本\x1b\\b\x1b]7711;x;P\x07c\x1b]0;cut".as_bytes();
        let found = oscs(stream);
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[0].number, Some(9));
        assert_eq!(&stream[found[0].payload..found[0].terminator], "9;C:\\本".as_bytes());
        assert_eq!(found[1].number, Some(7711));
        assert_eq!(&stream[found[1].payload..found[1].terminator], b"x;P");
    }

    #[test]
    fn secrets_of_the_verified_channel_are_never_printed() {
        let token = "0123456789abcdef0123456789abcdef";
        let nonce = "fedcba9876543210fedcba9876543210";
        let other = "00112233445566778899aabbccddeeff";
        let stream = format!(
            "\x1b]7711;{token};H;bash;1234;2;full;n={nonce}\x1b\\$ \x1b]7711;{nonce};X;ZWNobw\x07\
             hi {token} {other}"
        );
        let shown = printable(stream.as_bytes());
        assert_eq!(
            shown,
            format!(
                "\\e]7711;<secret>;H;bash;1234;2;full;n=<secret>\\e\\\\$ \
                 \\e]7711;<secret>;X;ZWNobw\\ahi <secret> {other}"
            ),
            "a secret is redacted wherever it occurs; other hex text is a program's own"
        );
        // A sequence that lost its introducer, and one that is not finished yet.
        let mangled = format!("7711;{nonce};P\x07 and \x1b]7711;{token};H;ba");
        let shown = printable(mangled.as_bytes());
        assert!(!shown.contains(nonce) && !shown.contains(token), "{shown}");
        for max in [8, 40, 70, 200] {
            let tail = printable_tail(stream.as_bytes(), max);
            assert!(!tail.contains(nonce) && !tail.contains(&nonce[..12]), "{max}: {tail}");
            // A cut inside a secret must not show its first digits either.
            for cut in 0..stream.len() {
                let head = printable_head(&stream.as_bytes()[..cut], stream.as_bytes(), max);
                assert!(
                    !head.contains(&nonce[..8]) && !head.contains(&token[..8]),
                    "{cut}/{max}: {head}"
                );
            }
        }
        assert_eq!(printable(b"a\xffb\r\n"), "a\\xffb\\r\\n");
        // A token printed where no hello reveals it is found only by its known value, which
        // the fixture takes out of the stream with `replace_all` before anything reads it.
        let bare = format!("a mangled hello \\{token}\\ and {token} again");
        let cleaned = replace_all(bare.as_bytes(), token.as_bytes(), b"<secret>");
        let shown = printable(&cleaned);
        assert!(!shown.contains(&token[..8]), "{shown}");
        assert_eq!(replace_all(b"abc", b"", b"x"), b"abc");
        assert_eq!(replace_all(b"xaxa", b"a", b"<>"), b"x<>x<>");
    }
}

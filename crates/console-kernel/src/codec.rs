//! Field encoding of the kernel channel (spec §4.3 "encoding fixed in the kernel protocol ADR").
//!
//! A message is one line of text, ended by LF; its fields are separated by one space. A field
//! that carries text the user or the shell controls (command text, a path, a completion) is a
//! **text field**: the character `=` followed by the text, percent-encoded. Every shell can
//! read and write that without another program:
//!
//! | Shell | Decode | Encode |
//! |---|---|---|
//! | PowerShell | `[Uri]::UnescapeDataString` | `[Uri]::EscapeDataString` |
//! | bash, zsh | replace `%` by `\x`, then `printf %b` | a few `${s//x/y}` substitutions |
//! | fish | `string unescape --style=url` | `string escape --style=url` |
//!
//! * The **encoder** must encode `%`, every byte below `0x21` (controls and the space), and
//!   `0x7F`; it may encode any other byte. Host → shell messages are encoded strictly
//!   ([`encode`]: everything outside the RFC 3986 unreserved set), because fish's decoder
//!   rejects non-ASCII input and reads `+` as a space.
//! * The **decoder** ([`decode`]) turns every `%XX` into its byte and takes every other byte as
//!   it is. A `%` that is not followed by two hex digits is an error. Invalid UTF-8 in the
//!   result is replaced (spec §10.3), never an error.
//! * The leading `=` keeps a text field from being empty, so that a shell that splits on runs
//!   of spaces (bash `read`) still counts the fields right.

use crate::error::MessageError;

/// The first character of every text field.
pub const TEXT_PREFIX: char = '=';

/// Percent-encodes `text` strictly: every byte outside `A–Z a–z 0–9 - . _ ~` becomes `%XX`
/// (upper-case hex). The result is ASCII without spaces.
pub fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for &byte in text.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(hex_digit(byte >> 4));
            out.push(hex_digit(byte & 0x0F));
        }
    }
    out
}

/// `text` as a text field: [`TEXT_PREFIX`] and the strict encoding of `text`.
pub fn text_field(text: &str) -> String {
    let mut field = String::with_capacity(text.len() + 1);
    field.push(TEXT_PREFIX);
    field.push_str(&encode(text));
    field
}

/// Decodes a percent-encoded field (without its [`TEXT_PREFIX`]) into text.
pub fn decode(field: &str) -> Result<String, MessageError> {
    decode_bytes(field.as_bytes())
}

/// Decodes a text field given as bytes: it must start with [`TEXT_PREFIX`]; any byte may
/// follow, raw or percent-encoded.
pub fn decode_text_field_bytes(field: &[u8]) -> Result<String, MessageError> {
    match field.split_first() {
        Some((b'=', rest)) => decode_bytes(rest),
        _ => Err(MessageError::NotText),
    }
}

/// Decodes a percent-encoded field (without its [`TEXT_PREFIX`]) given as bytes; invalid UTF-8
/// in the result is replaced.
pub fn decode_bytes(bytes: &[u8]) -> Result<String, MessageError> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' {
            let (Some(high), Some(low)) =
                (bytes.get(at + 1).and_then(hex_value), bytes.get(at + 2).and_then(hex_value))
            else {
                return Err(MessageError::BadEscape);
            };
            out.push(high << 4 | low);
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// Decodes a text field: it must start with [`TEXT_PREFIX`].
pub fn decode_text_field(field: &str) -> Result<String, MessageError> {
    match field.strip_prefix(TEXT_PREFIX) {
        Some(rest) => decode(rest),
        None => Err(MessageError::NotText),
    }
}

fn hex_digit(nibble: u8) -> char {
    char::from(b"0123456789ABCDEF"[usize::from(nibble)])
}

fn hex_value(byte: &u8) -> Option<u8> {
    char::from(*byte).to_digit(16).and_then(|digit| u8::try_from(digit).ok())
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn strict_encoding_keeps_only_unreserved_bytes() {
        assert_eq!(encode("echo hi"), "echo%20hi");
        assert_eq!(encode("a+b=c%d"), "a%2Bb%3Dc%25d");
        assert_eq!(encode("C:\\Users\\x y"), "C%3A%5CUsers%5Cx%20y");
        assert_eq!(encode("line1\nline2\r\t"), "line1%0Aline2%0D%09");
        assert_eq!(encode("\u{e9}"), "%C3%A9");
        assert_eq!(encode("-._~AZaz09"), "-._~AZaz09");
        assert_eq!(encode(""), "");
    }

    #[test]
    fn the_decoder_takes_what_shells_send() {
        // Minimal encodings, as the shells write them: only what must be encoded is.
        assert_eq!(decode("C:\\Program%20Files\\x").unwrap(), "C:\\Program Files\\x");
        assert_eq!(decode("/home/u/dir%25é").unwrap(), "/home/u/dir%é");
        assert_eq!(decode("%c3%a9").unwrap(), "é", "lower-case hex is accepted");
        assert_eq!(decode("a+b").unwrap(), "a+b", "a plus is a plus");
        for bad in ["%", "%4", "%G1", "x%zz"] {
            assert!(matches!(decode(bad), Err(MessageError::BadEscape)), "{bad}");
        }
        // Invalid UTF-8 is replaced, not an error.
        assert_eq!(decode("%FF").unwrap(), "\u{fffd}");
    }

    #[test]
    fn text_fields_are_never_empty() {
        assert_eq!(text_field(""), "=");
        assert_eq!(decode_text_field("=").unwrap(), "");
        assert!(matches!(decode_text_field("abc"), Err(MessageError::NotText)));
    }

    proptest! {
        #[test]
        fn every_text_round_trips(text in "\\PC*|[\\x00-\\x7f]*") {
            let field = text_field(&text);
            prop_assert!(field.is_ascii());
            prop_assert!(!field.contains(' ') && !field.contains('\n'));
            prop_assert_eq!(decode_text_field(&field).unwrap(), text);
        }
    }
}

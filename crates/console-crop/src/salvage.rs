//! The fallback text of a message that cannot be read as JSON (spec §9.1: an invalid or
//! oversized submission becomes an error item showing its fallback text).
//!
//! A message that does not parse, or of which only the first [`crate::wire::MAX_JSON_BYTES`]
//! were read because it is larger, may still name its fallback text near the top. [`top_level_string`]
//! walks the top-level object of such bytes without building it: string keys, a colon, and a
//! value it skips (strings, numbers, literals, nested objects and arrays, counted by depth, not by
//! recursion), until it finds the key or the input stops making sense. A string value cut off by
//! the end of the input is kept as far as it goes. Memory and time are linear in the input.

use console_domain::item::sanitize_fallback_text;

use crate::message::normalize_text;

/// A cursor over the bytes of a JSON text.
struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

/// How a string ended.
enum Ended {
    /// At its closing quote.
    Closed,
    /// At the end of the input.
    Cut,
}

impl Cursor<'_> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.at += 1;
        }
    }

    fn eat(&mut self, byte: u8) -> Option<()> {
        (self.peek() == Some(byte)).then(|| self.at += 1)
    }

    /// Four hex digits of a `\u` escape.
    fn hex4(&mut self) -> Option<u32> {
        let digits = self.bytes.get(self.at..self.at.checked_add(4)?)?;
        let text = std::str::from_utf8(digits).ok()?;
        let value = u32::from_str_radix(text, 16).ok()?;
        self.at += 4;
        Some(value)
    }

    /// A string at the cursor (after its opening quote), decoded into `out` when given.
    /// `None` for an invalid escape.
    fn string(&mut self, mut out: Option<&mut Vec<u8>>) -> Option<Ended> {
        loop {
            let Some(byte) = self.peek() else { return Some(Ended::Cut) };
            self.at += 1;
            match byte {
                b'"' => return Some(Ended::Closed),
                b'\\' => {
                    let Some(escape) = self.peek() else { return Some(Ended::Cut) };
                    self.at += 1;
                    let decoded = match escape {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => {
                            let Some(first) = self.hex4() else {
                                return if self.at + 4 > self.bytes.len() {
                                    Some(Ended::Cut)
                                } else {
                                    None
                                };
                            };
                            if (0xD800..0xDC00).contains(&first)
                                && self.bytes.get(self.at..self.at + 2) == Some(&b"\\u"[..])
                            {
                                self.at += 2;
                                let second = self.hex4().unwrap_or(0);
                                if (0xDC00..0xE000).contains(&second) {
                                    let combined =
                                        0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00);
                                    char::from_u32(combined).unwrap_or('\u{FFFD}')
                                } else {
                                    '\u{FFFD}'
                                }
                            } else {
                                char::from_u32(first).unwrap_or('\u{FFFD}')
                            }
                        }
                        _ => return None,
                    };
                    if let Some(out) = out.as_deref_mut() {
                        let mut buffer = [0u8; 4];
                        out.extend_from_slice(decoded.encode_utf8(&mut buffer).as_bytes());
                    }
                }
                byte => {
                    if let Some(out) = out.as_deref_mut() {
                        out.push(byte);
                    }
                }
            }
        }
    }

    /// Skips one value at the cursor. `None` when the input ends or stops making sense.
    fn skip_value(&mut self) -> Option<()> {
        match self.peek()? {
            b'"' => {
                self.at += 1;
                matches!(self.string(None)?, Ended::Closed).then_some(())
            }
            b'{' | b'[' => {
                let mut depth = 0usize;
                loop {
                    match self.peek()? {
                        b'"' => {
                            self.at += 1;
                            if matches!(self.string(None)?, Ended::Cut) {
                                return None;
                            }
                            continue;
                        }
                        b'{' | b'[' => depth += 1,
                        b'}' | b']' => {
                            depth = depth.checked_sub(1)?;
                            if depth == 0 {
                                self.at += 1;
                                return Some(());
                            }
                        }
                        _ => {}
                    }
                    self.at += 1;
                }
            }
            _ => {
                let start = self.at;
                while self.peek().is_some_and(|b| !b",}] \t\r\n".contains(&b)) {
                    self.at += 1;
                }
                (self.at > start && self.peek().is_some()).then_some(())
            }
        }
    }
}

/// The value of the string member `key` of the top-level object in `bytes`, read as far as the
/// bytes allow (module documentation); `None` when it is not found.
#[must_use]
pub fn top_level_string(bytes: &[u8], key: &str) -> Option<String> {
    let mut cursor = Cursor { bytes, at: 0 };
    cursor.whitespace();
    cursor.eat(b'{')?;
    loop {
        cursor.whitespace();
        cursor.eat(b'"')?;
        let mut name = Vec::new();
        if !matches!(cursor.string(Some(&mut name))?, Ended::Closed) {
            return None;
        }
        cursor.whitespace();
        cursor.eat(b':')?;
        cursor.whitespace();
        if name == key.as_bytes() && cursor.peek() == Some(b'"') {
            cursor.at += 1;
            let mut value = Vec::new();
            cursor.string(Some(&mut value))?;
            return Some(String::from_utf8_lossy(&value).into_owned());
        }
        cursor.skip_value()?;
        cursor.whitespace();
        cursor.eat(b',')?;
    }
}

/// The fallback text named in `bytes`, made valid for an error item ([`normalize_text`],
/// [`sanitize_fallback_text`]); empty when none is found.
#[must_use]
pub fn fallback_text(bytes: &[u8]) -> String {
    top_level_string(bytes, "fallback_text")
        .map(|text| sanitize_fallback_text(&normalize_text(&text)))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn the_fallback_text_is_found_in_broken_and_cut_messages() {
        let broken = br#"{"crop":1,"payload":{"a":[1,{"b":"}"}]},"fallback_text":"line\nnext \u00e9 \ud83d\ude00","kind":"#;
        assert_eq!(fallback_text(broken), "line\nnext \u{e9} \u{1f600}");
        let cut = br#"{"crop":1, "fallback_text" : "all of this is ke"#;
        assert_eq!(fallback_text(cut), "all of this is ke");
        assert_eq!(
            top_level_string(br#"{"kind":"console.table","x":"#, "kind").as_deref(),
            Some("console.table")
        );
        assert_eq!(fallback_text(br#"{"fallback_text":1}"#), "");
        assert_eq!(fallback_text(b"[\"fallback_text\"]"), "");
        assert_eq!(fallback_text(br#"{"payload":[1,2"#), "");
        assert_eq!(fallback_text(br#"{"fallback_text":"a\u001b[2Jb"}"#), "a[2Jb");
        assert_eq!(fallback_text(br#"{"fallback_text":"\x"}"#), "");
    }

    proptest! {
        #[test]
        fn no_input_panics(bytes in proptest::collection::vec(any::<u8>(), 0..300)) {
            let _ = fallback_text(&bytes);
        }

        #[test]
        fn json_like_input_never_panics(text in r#"\{("fallback_text"|"k"|:|,|"|\\u[0-9a-fd]{0,4}|\\|\[|\]|\{|\}|1| )*"#) {
            let found = fallback_text(text.as_bytes());
            prop_assert!(found.len() <= text.len() * 3);
        }
    }
}

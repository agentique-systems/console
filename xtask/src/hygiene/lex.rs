//! A minimal Rust lexer for the hygiene scanners (spec §11.1 rule 4, §12).
//!
//! It only answers one question per byte: is this code, a comment, or a string/char literal?
//! The scanners then search the code-only view, so `cfg(windows)` in a doc comment or in a test
//! fixture string never counts as OS-specific code.

/// What a source byte belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Tokens the compiler sees.
    Code,
    /// Line, block, and doc comments.
    Comment,
    /// String, raw string, byte string, C string, char, and byte literals (including quotes).
    Literal,
}

/// A source file with every byte classified.
pub(crate) struct Lexed<'a> {
    src: &'a str,
    kinds: Vec<Kind>,
}

impl<'a> Lexed<'a> {
    /// Classifies `src`. Never fails: unterminated comments and literals run to the end.
    pub(crate) fn new(src: &'a str) -> Self {
        Self { src, kinds: classify(src.as_bytes()) }
    }

    /// The source with everything except code replaced by spaces. Byte offsets and line
    /// numbers are the same as in the original.
    pub(crate) fn code(&self) -> String {
        self.view(Kind::Code)
    }

    /// The source with everything except comments replaced by spaces.
    pub(crate) fn comments(&self) -> String {
        self.view(Kind::Comment)
    }

    /// The source with everything except string and character literals replaced by spaces,
    /// **line breaks outside literals included**: literals that follow each other in the code
    /// (the elements of an argument list, one per line) read as one line of text. Line breaks
    /// inside a literal are kept. Byte offsets are the same as in the original.
    pub(crate) fn literals_joined(&self) -> String {
        let mut out = String::with_capacity(self.src.len());
        for (at, ch) in self.src.char_indices() {
            if self.kinds[at] == Kind::Literal {
                out.push(ch);
            } else {
                out.extend(std::iter::repeat_n(' ', ch.len_utf8()));
            }
        }
        out
    }

    fn view(&self, keep: Kind) -> String {
        let mut out = String::with_capacity(self.src.len());
        for (at, ch) in self.src.char_indices() {
            if ch == '\n' || self.kinds[at] == keep {
                out.push(ch);
            } else {
                // One space per byte keeps offsets aligned with the original.
                out.extend(std::iter::repeat_n(' ', ch.len_utf8()));
            }
        }
        out
    }
}

fn classify(b: &[u8]) -> Vec<Kind> {
    let n = b.len();
    let mut kinds = vec![Kind::Code; n];
    let mut mark = |from: usize, to: usize, kind: Kind| {
        for slot in &mut kinds[from..to.min(n)] {
            *slot = kind;
        }
    };
    let mut i = 0;
    while i < n {
        match b[i] {
            b'/' if b.get(i + 1) == Some(&b'/') => {
                let end = b[i..].iter().position(|&c| c == b'\n').map_or(n, |p| i + p);
                mark(i, end, Kind::Comment);
                i = end;
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                let end = block_comment_end(b, i);
                mark(i, end, Kind::Comment);
                i = end;
            }
            b'"' => {
                let end = cooked_string_end(b, i + 1);
                mark(i, end, Kind::Literal);
                i = end;
            }
            b'\'' => match char_literal_end(b, i) {
                Some(end) => {
                    mark(i, end, Kind::Literal);
                    i = end;
                }
                // A lifetime or a loop label: plain code.
                None => i += 1,
            },
            c if is_ident_byte(c) => {
                let start = i;
                while i < n && is_ident_byte(b[i]) {
                    i += 1;
                }
                if let Some(end) = prefixed_literal_end(b, start, i) {
                    mark(start, end, Kind::Literal);
                    i = end;
                }
            }
            _ => i += 1,
        }
    }
    kinds
}

/// End (exclusive) of the block comment that starts at `start`. Block comments nest.
fn block_comment_end(b: &[u8], start: usize) -> usize {
    let mut depth = 1usize;
    let mut i = start + 2;
    while i < b.len() {
        if b[i..].starts_with(b"/*") {
            depth += 1;
            i += 2;
        } else if b[i..].starts_with(b"*/") {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return i;
            }
        } else {
            i += 1;
        }
    }
    b.len()
}

/// End (exclusive) of a `"…"` string whose contents start at `from`.
fn cooked_string_end(b: &[u8], from: usize) -> usize {
    let mut i = from;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'"' => return i + 1,
            _ => i += 1,
        }
    }
    b.len()
}

/// End (exclusive) of a raw string whose hashes or opening quote start at `from`
/// (just after the `r`). `None` when this is not a raw string (for example `r#ident`).
fn raw_string_end(b: &[u8], from: usize) -> Option<usize> {
    let hashes = b[from..].iter().take_while(|&&c| c == b'#').count();
    let open = from + hashes;
    if b.get(open) != Some(&b'"') {
        return None;
    }
    let mut i = open + 1;
    while i < b.len() {
        if b[i] == b'"' && b[i + 1..].iter().take(hashes).filter(|&&c| c == b'#').count() == hashes
        {
            return Some(i + 1 + hashes);
        }
        i += 1;
    }
    Some(b.len())
}

/// End (exclusive) of the char literal that starts with the quote at `at`, or `None` when the
/// quote starts a lifetime or label instead.
fn char_literal_end(b: &[u8], at: usize) -> Option<usize> {
    let first = *b.get(at + 1)?;
    if first == b'\\' {
        // Escapes: '\n', '\'', '\x7f', '\u{10FFFF}'. The byte after the backslash is part of
        // the escape even when it is a quote.
        let close = b.get(at + 3..)?.iter().take(10).position(|&c| c == b'\'')?;
        return Some(at + 3 + close + 1);
    }
    if first == b'\'' || first == b'\n' {
        return None;
    }
    let width = match first {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        _ => 4,
    };
    (b.get(at + 1 + width) == Some(&b'\'')).then_some(at + 2 + width)
}

/// Handles literals that start with an identifier-like prefix: `r"…"`, `r#"…"#`, `b"…"`,
/// `br"…"`, `c"…"`, `cr"…"`, and `b'…'`. `word_start..word_end` is the identifier just read.
fn prefixed_literal_end(b: &[u8], word_start: usize, word_end: usize) -> Option<usize> {
    match &b[word_start..word_end] {
        b"r" | b"br" | b"cr" => raw_string_end(b, word_end),
        b"b" | b"c" if b.get(word_end) == Some(&b'"') => Some(cooked_string_end(b, word_end + 1)),
        b"b" if b.get(word_end) == Some(&b'\'') => char_literal_end(b, word_end),
        _ => None,
    }
}

/// True for bytes that can be part of an identifier or number. Non-ASCII bytes count, so a
/// Unicode identifier is never split.
pub(crate) fn is_ident_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80
}

/// Byte offsets at which `word` occurs in `text` as a whole identifier.
pub(crate) fn find_words<'t>(text: &'t str, word: &'t str) -> impl Iterator<Item = usize> + 't {
    let bytes = text.as_bytes();
    text.match_indices(word).map(|(at, _)| at).filter(move |&at| {
        let before = at.checked_sub(1).map(|p| bytes[p]);
        let after = bytes.get(at + word.len()).copied();
        !before.is_some_and(is_ident_byte) && !after.is_some_and(is_ident_byte)
    })
}

/// 1-based line number of byte `offset` in `src`.
pub(crate) fn line_of(src: &str, offset: usize) -> usize {
    src.as_bytes()[..offset.min(src.len())].iter().filter(|&&c| c == b'\n').count() + 1
}

/// First index at or after `from` that is not ASCII whitespace.
pub(crate) fn skip_ws(b: &[u8], from: usize) -> usize {
    let mut i = from;
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

/// Index of the delimiter that closes the `(`, `[`, or `{` at `open`, in code-only text.
pub(crate) fn matching_close(b: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, &c) in b.iter().enumerate().skip(open) {
        match c {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(src: &str) -> String {
        Lexed::new(src).code()
    }

    #[test]
    fn views_keep_length_and_lines() {
        let src = "let a = \"héllo\"; // ünï\nlet b = 'x';\n/* ü */ fn f() {}\n";
        let lexed = Lexed::new(src);
        for view in [lexed.code(), lexed.comments()] {
            assert_eq!(view.len(), src.len());
            assert_eq!(view.matches('\n').count(), src.matches('\n').count());
        }
    }

    #[test]
    fn joined_literals_keep_offsets_and_drop_line_breaks_between_literals() {
        let src = "f(\n    \"a\", // ü \"c\"\n    r#\"b\nd\"#,\n);\n";
        let joined = Lexed::new(src).literals_joined();
        assert_eq!(joined.len(), src.len());
        assert_eq!(joined.find("\"a\""), src.find("\"a\""));
        assert_eq!(joined.find("r#\"b"), src.find("r#\"b"));
        // Only the line break inside the raw string is left; code and comments are blank.
        assert_eq!(joined.matches('\n').count(), 1);
        assert_eq!(
            joined.split(' ').filter(|s| !s.is_empty()).collect::<Vec<_>>(),
            ["\"a\"", "r#\"b\nd\"#"]
        );
    }

    #[test]
    fn line_comments_and_doc_comments_are_not_code() {
        let out = code("a // b \"c\n/// d\n//! e\nf");
        assert!(out.contains('a') && out.contains('f'));
        assert!(!out.contains('b') && !out.contains('d') && !out.contains('e'));
        assert_eq!(Lexed::new("a // b").comments().trim(), "// b");
    }

    #[test]
    fn block_comments_nest() {
        let out = code("x /* a /* b */ c */ y /* unterminated z");
        assert_eq!(out.split_whitespace().collect::<Vec<_>>(), ["x", "y"]);
    }

    #[test]
    fn strings_with_escapes_are_literals() {
        let out = code(r#"a "b \" c" d "e\\" f"#);
        assert_eq!(out.split_whitespace().collect::<Vec<_>>(), ["a", "d", "f"]);
    }

    #[test]
    fn raw_byte_and_c_strings_are_literals() {
        let src = "a r\"b\" c r#\"d \" e\"# f br##\"g \"# h\"## i b\"j\" k c\"l\" m cr#\"n\"# o";
        assert_eq!(
            code(src).split_whitespace().collect::<Vec<_>>(),
            ["a", "c", "f", "i", "k", "m", "o"]
        );
    }

    #[test]
    fn raw_identifiers_stay_code() {
        assert_eq!(code("let r#type = 1;"), "let r#type = 1;");
    }

    #[test]
    fn char_literals_do_not_open_strings() {
        // A quote inside a char literal must not swallow the code that follows.
        let out = code(r#"let q = '"'; real(); let e = '\''; more(); let b = b'"'; end();"#);
        assert!(out.contains("real()") && out.contains("more()") && out.contains("end()"));
        assert!(!out.contains('"'));
    }

    #[test]
    fn lifetimes_and_labels_stay_code() {
        let src = "fn f<'a>(x: &'a str) -> &'a str { 'outer: loop { break 'outer; } }";
        assert_eq!(code(src), src);
    }

    #[test]
    fn unicode_char_literals_are_literals() {
        let out = code("let c = 'é'; let u = '\\u{10FFFF}'; tail();");
        assert!(out.contains("tail()"));
        assert!(!out.contains('é') && !out.contains("FFFF"));
    }

    #[test]
    fn find_words_respects_identifier_boundaries() {
        let text = "cfg cfg_attr my_cfg cfg!(x) #[cfg(y)]";
        assert_eq!(find_words(text, "cfg").collect::<Vec<_>>(), [0, 20, 30]);
    }

    #[test]
    fn matching_close_handles_nesting() {
        let text = b"(a(b)[c]{d}) e)";
        assert_eq!(matching_close(text, 0), Some(11));
        assert_eq!(matching_close(b"(a", 0), None);
    }

    #[test]
    fn line_of_counts_from_one() {
        assert_eq!(line_of("a\nb\nc", 0), 1);
        assert_eq!(line_of("a\nb\nc", 4), 3);
    }
}

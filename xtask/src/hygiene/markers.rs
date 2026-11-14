//! Rule 8: no unfinished markers in Rust sources (CLAUDE.md "Definition of done" item 4).

use super::lex::{self, Lexed};
use super::{Rule, Violation};

/// The comment tag that justifies an ignored test, for example
/// `// STATUS: needs WSL2, tracked in STATUS.md`. It must be on the attribute's line or the
/// line before it.
pub(crate) const IGNORE_JUSTIFICATION: &str = "STATUS:";

/// The prefix that marks an `unimplemented!` call as a work-package stub, for example
/// `unimplemented!("WP M0-04")`. Stubs are warnings; every other use is a violation.
const STUB_PREFIX: &str = "\"WP ";

/// Applies rule 8 to one Rust source file. Comments and string literals are ignored.
pub(crate) fn check(path: &str, src: &str) -> Vec<Violation> {
    let lexed = Lexed::new(src);
    let code = lexed.code();
    let bytes = code.as_bytes();
    let mut found = Vec::new();

    for at in macro_calls(&code, "todo") {
        let detail = "todo!() left in the code".to_string();
        found.push(Violation::error(Rule::Unfinished, path, lex::line_of(src, at.name), detail));
    }

    for at in macro_calls(&code, "unimplemented") {
        let line = lex::line_of(src, at.name);
        let argument = src[at.open + 1..].trim_start();
        if argument.starts_with(STUB_PREFIX) {
            let tag: String = argument[1..].chars().take_while(|&c| c != '"').collect();
            let detail = format!("stub: unimplemented!(\"{tag}\")");
            found.push(Violation::warning(Rule::Unfinished, path, line, detail));
        } else {
            let detail = "unimplemented!() without a work-package tag".to_string();
            found.push(Violation::error(Rule::Unfinished, path, line, detail));
        }
    }

    let comments = lexed.comments();
    let comment_lines: Vec<&str> = comments.lines().collect();
    for at in lex::find_words(&code, "ignore") {
        if !is_attribute_name(bytes, at) && !is_conditional_ignore(bytes, at) {
            continue;
        }
        let line = lex::line_of(src, at);
        // `line` is 1-based: index `line - 1` is the attribute's line, `line - 2` the one before.
        let justified = [line.checked_sub(1), line.checked_sub(2)]
            .into_iter()
            .flatten()
            .filter_map(|index| comment_lines.get(index))
            .any(|text| text.contains(IGNORE_JUSTIFICATION));
        if !justified {
            let detail = format!(
                "#[ignore] without a `{IGNORE_JUSTIFICATION}` comment on the same or previous line"
            );
            found.push(Violation::error(Rule::Unfinished, path, line, detail));
        }
    }

    found.sort_by_key(|v| v.line);
    found
}

/// Offsets of one `name!(…)` macro call.
struct MacroCall {
    /// Offset of the macro name.
    name: usize,
    /// Offset of the opening delimiter.
    open: usize,
}

/// Finds calls of the macro `name` (any delimiter) in code-only text.
fn macro_calls<'c>(code: &'c str, name: &'c str) -> impl Iterator<Item = MacroCall> + 'c {
    let bytes = code.as_bytes();
    lex::find_words(code, name).filter_map(move |at| {
        let bang = lex::skip_ws(bytes, at + name.len());
        if bytes.get(bang) != Some(&b'!') {
            return None;
        }
        let open = lex::skip_ws(bytes, bang + 1);
        matches!(bytes.get(open), Some(b'(' | b'[' | b'{')).then_some(MacroCall { name: at, open })
    })
}

/// True when the identifier at `at` is the name of an attribute: `#[ignore]`,
/// `#[ignore = "…"]`, or `#![ignore]`.
fn is_attribute_name(bytes: &[u8], at: usize) -> bool {
    let before = &bytes[..at];
    let end = before.len() - before.iter().rev().take_while(|c| c.is_ascii_whitespace()).count();
    let Some((b'[', rest)) = before[..end].split_last().map(|(last, rest)| (*last, rest)) else {
        return false;
    };
    let end = rest.len() - rest.iter().rev().take_while(|c| c.is_ascii_whitespace()).count();
    let rest = &rest[..end];
    rest.ends_with(b"#") || rest.ends_with(b"#!")
}

/// True when the identifier at `at` is a direct argument of `#[cfg_attr(predicate, …)]`, as in
/// `#[cfg_attr(windows, ignore)]`. A conditionally ignored test needs a visible reason just
/// like an unconditional one (spec §11.4: skipped tests are never silent).
fn is_conditional_ignore(bytes: &[u8], at: usize) -> bool {
    let Some(hash) = bytes[..at].iter().rposition(|&c| c == b'#') else { return false };
    let mut i = lex::skip_ws(bytes, hash + 1);
    if bytes.get(i) == Some(&b'!') {
        i = lex::skip_ws(bytes, i + 1);
    }
    if bytes.get(i) != Some(&b'[') {
        return false;
    }
    i = lex::skip_ws(bytes, i + 1);
    const CFG_ATTR: &[u8] = b"cfg_attr";
    if !bytes[i..].starts_with(CFG_ATTR) {
        return false;
    }
    let open = lex::skip_ws(bytes, i + CFG_ATTR.len());
    // The identifier must be inside this attribute's argument list, not after it.
    let inside = bytes.get(open) == Some(&b'(')
        && open < at
        && lex::matching_close(bytes, open).is_none_or(|close| close > at);
    if !inside {
        return false;
    }
    let mut depth = 0usize;
    let mut last = b'(';
    for &c in &bytes[open..at] {
        match c {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        if !c.is_ascii_whitespace() {
            last = c;
        }
    }
    depth == 1 && last == b','
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hygiene::Severity;

    const PATH: &str = "crates/x/src/lib.rs";

    fn lines(src: &str, severity: Severity) -> Vec<usize> {
        check(PATH, src).into_iter().filter(|v| v.severity == severity).map(|v| v.line).collect()
    }

    #[test]
    fn clean_code_passes() {
        let src = "fn f() -> u8 {\n    1\n}\n\n#[test]\nfn t() {}\n";
        assert!(check(PATH, src).is_empty());
    }

    #[test]
    fn todo_is_a_violation() {
        let src = "fn f() {\n    todo!()\n}\nfn g() { todo!(\"later\") }\nfn h() { todo ! [] }\n";
        assert_eq!(lines(src, Severity::Error), [2, 4, 5]);
        let first = &check(PATH, src)[0];
        assert_eq!(
            first.to_string(),
            "crates/x/src/lib.rs:2: unfinished: todo!() left in the code"
        );
    }

    #[test]
    fn markers_in_comments_and_strings_are_ignored() {
        let src = "// todo!() later\n/// Never write `todo!()` or `#[ignore]`.\nconst A: &str = \"todo!() #[ignore] unimplemented!()\";\nfn my_todo() {}\nstruct S { ignore: bool }\n";
        assert!(check(PATH, src).is_empty());
    }

    #[test]
    fn work_package_stubs_are_warnings() {
        let src = "fn run() {\n    unimplemented!(\"WP M0-04\")\n}\n";
        let found = check(PATH, src);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].severity, Severity::Warning);
        assert_eq!(
            found[0].to_string(),
            "crates/x/src/lib.rs:2: unfinished: stub: unimplemented!(\"WP M0-04\")"
        );
    }

    #[test]
    fn untagged_unimplemented_is_a_violation() {
        let src = "fn a() { unimplemented!() }\nfn b() { unimplemented!(\"later\") }\n";
        assert_eq!(lines(src, Severity::Error), [1, 2]);
    }

    #[test]
    fn ignore_needs_a_status_comment() {
        let src = "#[test]\n#[ignore]\nfn a() {}\n\n#[test]\n#[ignore = \"slow\"]\nfn b() {}\n\n#![ignore]\n# [ ignore ]\nfn c() {}\n";
        assert_eq!(lines(src, Severity::Error), [2, 6, 9, 10]);
    }

    #[test]
    fn ignore_with_a_status_comment_passes() {
        let src = "#[test]\n// STATUS: needs WSL2, see STATUS.md\n#[ignore]\nfn a() {}\n\n#[test]\n#[ignore] // STATUS: needs zsh\nfn b() {}\n";
        assert!(check(PATH, src).is_empty());
    }

    #[test]
    fn status_must_be_a_comment_near_the_attribute() {
        // In the reason string, or two lines above, does not count.
        let src = "// STATUS: too far\n#[test]\n#[ignore = \"STATUS: in a string\"]\nfn a() {}\n";
        assert_eq!(lines(src, Severity::Error), [3]);
    }

    #[test]
    fn conditional_ignore_needs_a_status_comment_too() {
        let src = "#[cfg_attr(miri, ignore)]\nfn a() {}\n\n#[cfg_attr(not(all(a, b)), ignore = \"x\")]\nfn b() {}\n";
        assert_eq!(lines(src, Severity::Error), [1, 4]);
        let src = "// STATUS: needs a POSIX shell\n#[cfg_attr(miri, ignore)]\nfn a() {}\n";
        assert!(check(PATH, src).is_empty());
    }

    #[test]
    fn other_uses_of_the_word_ignore_pass() {
        let src = "#[serde(ignore)]\nstruct S;\n#[cfg_attr(ignore, allow(unused))]\nfn a() {}\n#[cfg_attr(test, arg(skip, ignore))]\nfn b() {}\nfn c(x: u8, ignore: bool) -> bool { ignore }\n";
        assert!(check(PATH, src).is_empty());
    }
}

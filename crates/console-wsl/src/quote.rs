//! Quoting a path for insertion at a shell prompt (spec §11.3 "drag-and-drop of files onto a
//! terminal inserts the path in the target session's syntax, quoted for that shell";
//! Scenario O).
//!
//! The quoted text is typed into the session like a paste, so it must be one shell word that
//! the shell reads back as exactly the path, whatever the path contains. The path is always
//! quoted, also when it needs no quoting (Scenario O shows `'C:\src\app\file.txt'`).
//!
//! | Shell | Form | Inside the quotes |
//! |---|---|---|
//! | POSIX (`sh`, bash, zsh, dash, ksh) | `'…'` | `'` becomes `'\''`; everything else is literal |
//! | fish | `'…'` | `\` becomes `\\` and `'` becomes `\'` (fish reads exactly these two escapes inside single quotes); everything else is literal |
//! | PowerShell (5.1 and 7) | `'…'` | `'` and the typographic quotes U+2018–U+201B are doubled (PowerShell reads all of them as a single quote); everything else is literal |
//! | cmd | `"…"` | everything is literal except `%` and `"`, which cannot be escaped at an interactive prompt and are refused; trailing backslashes are doubled |
//!
//! **What cannot be quoted is refused, not approximated** ([`QuoteError`]):
//!
//! - Control characters. Typed into a terminal they act before the shell's quoting does
//!   (`^C` interrupts, ESC starts a key sequence, CR submits the line). Tab and line feed are
//!   the exception for POSIX shells, fish, and PowerShell, where a quoted string may span lines; the
//!   caller sends them inside a bracketed paste (spec §13.2 "Paste"). cmd has no multi-line
//!   strings, so it accepts no control character at all.
//! - For cmd: `"` (a cmd string cannot contain one, and no Windows file name does) and `%`
//!   (`%NAME%` is expanded inside quotes, and the interactive prompt has no escape for it).
//!
//! cmd with delayed expansion enabled (`cmd /v:on`, not the default) would also expand
//! `!NAME!`; that mode is not detectable from here and is not handled.
//!
//! The doubled trailing backslash for cmd keeps `"C:\dir\"` from ending in `\"`, which programs
//! using the C runtime's argument parser read as an escaped quote. cmd's own commands accept the
//! doubled separator (measured on Windows 10 19045: `cd /d "C:\\"` and `dir "…\etc\\"`).

/// The quoting rules of the shell that will read the path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShellQuoting {
    /// POSIX shells: `sh`, bash, zsh, dash, ksh. Not fish: fish reads `\\` and `\'` as escapes
    /// inside single quotes, so a path with a backslash would change.
    Posix,
    /// fish.
    Fish,
    /// Windows PowerShell 5.1 and PowerShell 7.
    PowerShell,
    /// `cmd.exe`.
    Cmd,
}

/// A path that cannot be written as one word of the target shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum QuoteError {
    /// The path contains a control character that would act on the terminal or the line editor
    /// instead of becoming part of the word.
    #[error("the path contains the control character {ch:?}, which cannot be typed at a prompt")]
    ControlCharacter {
        /// The offending character.
        ch: char,
    },
    /// The path contains a character the shell cannot represent inside a quoted word.
    #[error("{shell:?} cannot quote {ch:?}")]
    Unrepresentable {
        /// The shell the path was quoted for.
        shell: ShellQuoting,
        /// The offending character.
        ch: char,
    },
}

/// Quotes `path` as a single word for `shell`, for insertion at its prompt (spec §11.3,
/// Scenario O). The path must already be in the target session's syntax (see
/// [`crate::path::translate`]); this function changes no separator and no letter.
pub fn quote_for_shell(path: &str, shell: ShellQuoting) -> Result<String, QuoteError> {
    let allowed_control = |ch: char| match shell {
        ShellQuoting::Posix | ShellQuoting::Fish | ShellQuoting::PowerShell => {
            ch == '\t' || ch == '\n'
        }
        ShellQuoting::Cmd => false,
    };
    if let Some(ch) = path.chars().find(|ch| ch.is_control() && !allowed_control(*ch)) {
        return Err(QuoteError::ControlCharacter { ch });
    }

    let mut out = String::with_capacity(path.len() + 2);
    match shell {
        ShellQuoting::Posix => {
            out.push('\'');
            for ch in path.chars() {
                if ch == '\'' {
                    out.push_str("'\\''");
                } else {
                    out.push(ch);
                }
            }
            out.push('\'');
        }
        ShellQuoting::Fish => {
            out.push('\'');
            for ch in path.chars() {
                if matches!(ch, '\'' | '\\') {
                    out.push('\\');
                }
                out.push(ch);
            }
            out.push('\'');
        }
        ShellQuoting::PowerShell => {
            out.push('\'');
            for ch in path.chars() {
                // PowerShell's tokenizer treats these four as `'`; doubled, each stands for
                // itself.
                if matches!(ch, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
                    out.push(ch);
                }
                out.push(ch);
            }
            out.push('\'');
        }
        ShellQuoting::Cmd => {
            if let Some(ch) = path.chars().find(|ch| matches!(ch, '"' | '%')) {
                return Err(QuoteError::Unrepresentable { shell, ch });
            }
            out.push('"');
            out.push_str(path);
            let trailing = path.len() - path.trim_end_matches('\\').len();
            out.extend(std::iter::repeat_n('\\', trailing));
            out.push('"');
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    const ALL: [ShellQuoting; 4] =
        [ShellQuoting::Posix, ShellQuoting::Fish, ShellQuoting::PowerShell, ShellQuoting::Cmd];

    fn quote(path: &str, shell: ShellQuoting) -> String {
        quote_for_shell(path, shell).unwrap()
    }

    #[test]
    fn scenario_o_strings_are_exact() {
        assert_eq!(
            quote("C:\\src\\app\\file.txt", ShellQuoting::PowerShell),
            "'C:\\src\\app\\file.txt'"
        );
        assert_eq!(
            quote("/mnt/c/src/app/file.txt", ShellQuoting::Posix),
            "'/mnt/c/src/app/file.txt'"
        );
        assert_eq!(
            quote("C:\\src\\app\\file.txt", ShellQuoting::Cmd),
            "\"C:\\src\\app\\file.txt\""
        );
    }

    #[test]
    fn scenario_o_end_to_end_from_one_dropped_file() {
        use std::path::PathBuf;

        use console_domain::{EnvPath, ExecEnv};

        use crate::path::{DistroMounts, translate};

        // The workspace root is `C:\src\app`; Explorer hands over a Windows path.
        let dropped = EnvPath::Host(PathBuf::from("C:\\src\\app\\file.txt"));
        let mounts = DistroMounts::default();

        let EnvPath::Host(for_powershell) = translate(&dropped, &ExecEnv::Host, &mounts).unwrap()
        else {
            panic!("a host path stays a host path");
        };
        assert_eq!(
            quote(for_powershell.to_str().unwrap(), ShellQuoting::PowerShell),
            "'C:\\src\\app\\file.txt'"
        );

        let bash = ExecEnv::Wsl { distro: "Ubuntu".into() };
        let EnvPath::Wsl { path: for_bash, .. } = translate(&dropped, &bash, &mounts).unwrap()
        else {
            panic!("a WSL2 surface receives a WSL2 path");
        };
        assert_eq!(quote(&for_bash, ShellQuoting::Posix), "'/mnt/c/src/app/file.txt'");
    }

    #[test]
    fn posix_quoting_of_hostile_characters() {
        let table = [
            ("", "''"),
            ("/home/u/a b", "'/home/u/a b'"),
            ("/home/u/it's", "'/home/u/it'\\''s'"),
            ("'", "''\\'''"),
            ("''", "''\\'''\\'''"),
            ("/a/$HOME/$(id)/${x}", "'/a/$HOME/$(id)/${x}'"),
            ("/a/`id`", "'/a/`id`'"),
            ("/a/line1\nline2", "'/a/line1\nline2'"),
            ("/a/tab\there", "'/a/tab\there'"),
            ("/a/\"q\"/\\n/x\\", "'/a/\"q\"/\\n/x\\'"),
            ("/a/;rm -rf ~;/&|<>(){}[]*?!#~", "'/a/;rm -rf ~;/&|<>(){}[]*?!#~'"),
            ("-rf", "'-rf'"),
            ("/a/\u{2019}/é/文", "'/a/\u{2019}/é/文'"),
        ];
        for (path, quoted) in table {
            assert_eq!(quote(path, ShellQuoting::Posix), quoted, "{path:?}");
        }
    }

    #[test]
    fn fish_quoting_of_hostile_characters() {
        let table = [
            ("", "''"),
            ("/mnt/c/src/app/file.txt", "'/mnt/c/src/app/file.txt'"),
            ("/home/u/a b", "'/home/u/a b'"),
            ("/home/u/it's", r"'/home/u/it\'s'"),
            ("/a/$HOME/(id)/{x}", "'/a/$HOME/(id)/{x}'"),
            ("/a/`id`;x&y|z", "'/a/`id`;x&y|z'"),
            ("/a/line1\nline2", "'/a/line1\nline2'"),
            // fish reads `\\` and `\'` inside single quotes, so a backslash is doubled.
            (r"/a/x\", r"'/a/x\\'"),
            (r"/a/x\'y", r"'/a/x\\\'y'"),
            (r"/a/x\ny", r"'/a/x\\ny'"),
        ];
        for (path, quoted) in table {
            assert_eq!(quote(path, ShellQuoting::Fish), quoted, "{path:?}");
        }
    }

    #[test]
    fn powershell_quoting_of_hostile_characters() {
        let table = [
            ("", "''"),
            ("C:\\Program Files\\a b", "'C:\\Program Files\\a b'"),
            ("C:\\it's", "'C:\\it''s'"),
            ("'", "''''"),
            ("C:\\$env:USERPROFILE\\$(calc)\\${x}", "'C:\\$env:USERPROFILE\\$(calc)\\${x}'"),
            ("C:\\a`n`$b", "'C:\\a`n`$b'"),
            ("/a/line1\nline2", "'/a/line1\nline2'"),
            ("C:\\a;b&c|d\"e\"", "'C:\\a;b&c|d\"e\"'"),
            // Typographic quotes end a single-quoted string in PowerShell unless doubled.
            ("C:\\a\u{2018}b", "'C:\\a\u{2018}\u{2018}b'"),
            ("C:\\a\u{2019}; calc; \u{2019}", "'C:\\a\u{2019}\u{2019}; calc; \u{2019}\u{2019}'"),
            ("C:\\a\u{201A}b\u{201B}c", "'C:\\a\u{201A}\u{201A}b\u{201B}\u{201B}c'"),
            ("C:\\dir\\", "'C:\\dir\\'"),
            ("@args", "'@args'"),
        ];
        for (path, quoted) in table {
            assert_eq!(quote(path, ShellQuoting::PowerShell), quoted, "{path:?}");
        }
    }

    #[test]
    fn cmd_quoting_of_hostile_characters() {
        let table = [
            ("", "\"\""),
            ("C:\\Program Files\\a b", "\"C:\\Program Files\\a b\""),
            ("C:\\it's", "\"C:\\it's\""),
            ("C:\\a$b`c", "\"C:\\a$b`c\""),
            ("C:\\a&b|c<d>e^f(g)!h", "\"C:\\a&b|c<d>e^f(g)!h\""),
            // A trailing backslash must not escape the closing quote.
            ("C:\\", "\"C:\\\\\""),
            ("C:\\dir\\", "\"C:\\dir\\\\\""),
            ("C:\\dir\\\\", "\"C:\\dir\\\\\\\\\""),
            ("C:\\dir\\x", "\"C:\\dir\\x\""),
        ];
        for (path, quoted) in table {
            assert_eq!(quote(path, ShellQuoting::Cmd), quoted, "{path:?}");
        }
        for (path, ch) in [("C:\\100%\\x", '%'), ("C:\\%PATH%", '%'), ("C:\\a\"&calc&\"", '"')] {
            assert_eq!(
                quote_for_shell(path, ShellQuoting::Cmd),
                Err(QuoteError::Unrepresentable { shell: ShellQuoting::Cmd, ch }),
                "{path:?}"
            );
        }
        for (path, ch) in [("C:\\a\nb", '\n'), ("C:\\a\tb", '\t'), ("C:\\a\rb", '\r')] {
            assert_eq!(
                quote_for_shell(path, ShellQuoting::Cmd),
                Err(QuoteError::ControlCharacter { ch }),
                "{path:?}"
            );
        }
    }

    #[test]
    fn control_characters_are_refused_for_every_shell() {
        for ch in ['\0', '\u{3}', '\u{4}', '\u{8}', '\r', '\u{1b}', '\u{7f}', '\u{9b}', '\u{85}'] {
            let path = format!("/a/{ch}/b");
            for shell in ALL {
                assert_eq!(
                    quote_for_shell(&path, shell),
                    Err(QuoteError::ControlCharacter { ch }),
                    "{ch:?} {shell:?}"
                );
            }
        }
    }

    /// What a POSIX shell reads from a word made of single-quoted pieces and `\'`.
    fn posix_unquote(word: &str) -> Option<String> {
        let mut out = String::new();
        let mut chars = word.chars();
        while let Some(ch) = chars.next() {
            match ch {
                '\'' => loop {
                    match chars.next()? {
                        '\'' => break,
                        inner => out.push(inner),
                    }
                },
                '\\' => out.push(chars.next()?),
                // Anything else outside quotes would be subject to expansion or splitting.
                _ => return None,
            }
        }
        Some(out)
    }

    /// What fish reads from one single-quoted string; `None` if the string ends early.
    fn fish_unquote(word: &str) -> Option<String> {
        let mut chars = word.chars().peekable();
        if chars.next()? != '\'' {
            return None;
        }
        let mut out = String::new();
        loop {
            match chars.next()? {
                '\'' => return chars.next().is_none().then_some(out),
                '\\' => match chars.peek() {
                    Some('\'' | '\\') => out.push(chars.next()?),
                    _ => out.push('\\'),
                },
                ch => out.push(ch),
            }
        }
    }

    /// What PowerShell reads from one single-quoted string; `None` if the string ends early.
    fn powershell_unquote(word: &str) -> Option<String> {
        let is_quote =
            |ch: char| matches!(ch, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}');
        let mut chars = word.chars().peekable();
        if !is_quote(chars.next()?) {
            return None;
        }
        let mut out = String::new();
        loop {
            let ch = chars.next()?;
            if is_quote(ch) {
                match chars.peek() {
                    Some(next) if is_quote(*next) => {
                        chars.next();
                        out.push(ch);
                    }
                    None => return Some(out),
                    Some(_) => return None,
                }
            } else {
                out.push(ch);
            }
        }
    }

    proptest! {
        /// The shell reads back exactly the path, and nothing is left outside the quotes.
        #[test]
        fn posix_quoting_round_trips(path in "[^\\p{Cc}]{0,40}|[ -~\\t\\n'$`\\\\\"]{0,40}") {
            let quoted = quote(&path, ShellQuoting::Posix);
            prop_assert_eq!(posix_unquote(&quoted), Some(path));
        }

        #[test]
        fn fish_quoting_round_trips(path in "[^\\p{Cc}]{0,40}|[ -~\\t\\n'$`\\\\\"]{0,40}") {
            let quoted = quote(&path, ShellQuoting::Fish);
            prop_assert_eq!(fish_unquote(&quoted), Some(path));
        }

        #[test]
        fn powershell_quoting_round_trips(
            path in "[^\\p{Cc}]{0,40}|[ -~\\t\\n'\u{2018}\u{2019}\u{201A}\u{201B}$`]{0,40}"
        ) {
            let quoted = quote(&path, ShellQuoting::PowerShell);
            prop_assert_eq!(powershell_unquote(&quoted), Some(path));
        }

        /// Very long paths (Windows long paths reach 32,767 UTF-16 units; Linux `PATH_MAX` is
        /// 4096 bytes) of spaces, quotes, `$`, backticks, and non-ASCII text: every shell reads
        /// back exactly the path.
        #[test]
        fn long_paths_round_trip_in_every_shell(
            parts in prop::collection::vec("[ a-z'$`\"\\\\\u{e9}\u{4e2d}\u{1f600}\u{2019}]{16,64}", 60..160)
        ) {
            let path = format!("/{}", parts.join("/"));
            prop_assert!(path.len() > 1000);
            prop_assert_eq!(posix_unquote(&quote(&path, ShellQuoting::Posix)), Some(path.clone()));
            prop_assert_eq!(fish_unquote(&quote(&path, ShellQuoting::Fish)), Some(path.clone()));
            let windows = path.replace(['"', '/'], "\\");
            prop_assert_eq!(
                powershell_unquote(&quote(&windows, ShellQuoting::PowerShell)),
                Some(windows.clone())
            );
        }

        /// A quoted cmd word has exactly two `"`, no `%`, and no control character, so cmd
        /// neither splits nor expands it.
        #[test]
        fn cmd_quoting_is_one_inert_word(path in "\\PC{0,40}") {
            match quote_for_shell(&path, ShellQuoting::Cmd) {
                Ok(quoted) => {
                    prop_assert!(quoted.starts_with('"') && quoted.ends_with('"') && quoted.len() >= 2);
                    let inner = &quoted[1..quoted.len() - 1];
                    prop_assert!(!inner.contains(['"', '%']));
                    prop_assert!(!inner.chars().any(char::is_control));
                    // An even number of backslashes before the closing quote.
                    let trailing = inner.len() - inner.trim_end_matches('\\').len();
                    prop_assert_eq!(trailing % 2, 0);
                    prop_assert!(inner.starts_with(path.as_str()));
                }
                Err(_) => prop_assert!(path.contains(['"', '%'])),
            }
        }
    }
}

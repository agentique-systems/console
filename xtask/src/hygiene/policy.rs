//! Rule 9: nothing in the repository overrides PowerShell's execution policy (STATUS F-53;
//! ADR-008 Amendment B "the product never passes a policy switch"; `docs/progress/wp/COMMON.md`
//! "Never override the machine's PowerShell execution policy").
//!
//! The execution policy belongs to the owner of the machine. A tool or a test that needs a
//! script runs it under that policy and prints `SKIP: <reason>` when the policy refuses; it
//! never starts PowerShell with a switch that sets another policy, never sets the process-scope
//! policy through the environment, and never hides the script in an encoded command line.
//!
//! # What is read
//!
//! Tracked source and script files: the extensions in [`SCANNED_EXTENSIONS`], and any file that
//! starts with `#!`. Markdown is not read: ADRs, STATUS, briefs, and reports must be able to
//! discuss the switch. In `.rs` files only string literals are read (a switch reaches a process
//! as a string), so doc comments may discuss it too; in every other file the whole text is
//! read, comments included.
//!
//! **`.claude/` is not read.** It holds the machine owner's configuration of their own tooling
//! (`.claude/settings.json` starts the project's hooks with the switch). That choice is the
//! owner's, not the repository's code, and no work package may edit it.
//!
//! # What is found (letter case is ignored)
//!
//! | Pattern | Example |
//! |---|---|
//! | the policy parameter, with `-`, `--`, or `/` in front | `-ExecutionPolicy`, `/executionpolicy` |
//! | its alias, with one `-` | `-ep` |
//! | an abbreviation of it (`ex` … `executionpolic`) followed by `Bypass`, `Unrestricted`, `RemoteSigned`, `AllSigned`, or `Restricted` | `-ex Bypass`, `"-exec", "RemoteSigned"` |
//! | the cmdlet that sets a policy | `Set-ExecutionPolicy` |
//! | the process-scope variable set to one of those policy names | `$env:PSExecutionPolicyPreference = 'Bypass'`, `.env("PSExecutionPolicyPreference", "Bypass")` |
//! | the encoded-command parameter, with `-`, `--`, or `/` in front | `-EncodedCommand` |
//! | its usual abbreviation, with one `-` | `-enc` |
//!
//! A pattern must be a whole word: `Get-ExecutionPolicy`, `-Encoding`, `-encode`, `step-ep`,
//! and `find -exec rm` are not findings. `-enc` is also how a script could abbreviate a
//! cmdlet's `-Encoding`; spell that parameter out. Removing or reading
//! `PSExecutionPolicyPreference` is legal and wanted: a harness removes an inherited override
//! from its child's environment that way (`env_remove`, `Remove-Item Env:…`, `= $null`).
//!
//! # Where an override may stay
//!
//! Only in [`POLICY_ALLOW`]: an exact path, and in it the exact lines (each known by a text the
//! line contains), each entry with its reason. Everything else is an error, and so is an entry
//! line that no longer holds an override (remove the entry with the line).
//!
//! # What is NOT found, and stays a review matter
//!
//! - the shortest encoded-command spellings `-e` and `-ec`, and an abbreviated policy switch
//!   whose value is on another line of a script or is not a literal policy name (`set -e` and
//!   `set -ex` are everywhere in shell scripts);
//! - the process-scope variable set to a value that is not a literal policy name (a variable,
//!   a constant, `format!`);
//! - a switch built at run time (`format!`, concatenation, a variable).

use super::lex::{self, Lexed};
use super::{Rule, Violation, text};

/// Extensions of the files this rule reads, compared without regard to case: Rust sources,
/// PowerShell, `cmd`, and POSIX shell scripts, and the configuration formats that carry launch
/// lines (manifests, CI workflows, tool settings).
pub(crate) const SCANNED_EXTENSIONS: &[&str] = &[
    "rs", "ps1", "psm1", "psd1", "cmd", "bat", "sh", "bash", "zsh", "fish", "toml", "yml", "yaml",
    "json",
];

/// The directory this rule never reads: the machine owner's configuration (see the module
/// documentation).
pub(crate) const OWNER_CONFIGURATION: &str = ".claude/";

/// One entry of [`POLICY_ALLOW`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Allowed {
    /// The repository-relative path of one file, compared exactly.
    pub path: &'static str,
    /// The lines of that file that may hold an override, each known by a text that the line
    /// contains (compared exactly, letter case included). Empty only for the rule's own source,
    /// which must spell every pattern it looks for.
    pub lines: &'static [&'static str],
    /// Why these lines may hold an override.
    pub reason: &'static str,
}

/// The only places that may spell an override (see the module documentation).
pub(crate) const POLICY_ALLOW: &[Allowed] = &[
    Allowed {
        path: "xtask/src/hygiene/policy.rs",
        lines: &[],
        reason: "the rule itself: the patterns it looks for and the fixtures of its unit tests",
    },
    Allowed {
        path: "crates/console-shell/src/inject.rs",
        lines: &[
            r#"&["-EncodedCommand", "RwBlAHQALQBEAGEAdABlAA=="]"#,
            r#"&["-NoLogo", "-ExecutionPolicy"]"#,
            r#"&["-ExecutionPolicy", "Restricted"]"#,
            r#"&["-ex", "Bypass", "-NoLogo"]"#,
            r#"&["-ep", "RemoteSigned"]"#,
        ],
        reason: "unit-test data: launch arguments a user may have configured, given to the \
                 classifier, which must keep them and add none (ADR-008 Amendment B)",
    },
    Allowed {
        path: "crates/console-shell/tests/live/powershell.rs",
        lines: &[r#"args: &["-ExecutionPolicy", "Restricted"]"#],
        reason: "measures injection under the strictest policy (spec §5.4: it must work under \
                 the default policy without changing it); a stricter policy loosens nothing \
                 (COMMON.md)",
    },
];

/// True when the rule reads `path`: a source or script file outside [`OWNER_CONFIGURATION`].
/// `first_bytes` are the first bytes of the file (a `#!` line makes any file a script).
pub(crate) fn in_scope(path: &str, first_bytes: &[u8]) -> bool {
    if path.starts_with(OWNER_CONFIGURATION) {
        return false;
    }
    let listed = text::extension(path).is_some_and(|ext| {
        SCANNED_EXTENSIONS.iter().any(|scanned| ext.eq_ignore_ascii_case(scanned))
    });
    listed || first_bytes.starts_with(b"#!")
}

/// The policy parameter of `powershell.exe` and `pwsh`, lower case.
const POLICY_PARAMETER: &str = "executionpolicy";
/// The alias of [`POLICY_PARAMETER`].
const POLICY_ALIAS: &str = "ep";
/// The cmdlet that sets a policy, lower case.
const POLICY_CMDLET: &str = "set-executionpolicy";
/// The environment variable that holds the process-scope policy, lower case. PowerShell started
/// with a policy switch sets it for its children; anything else that sets it overrides the
/// machine's policy for every PowerShell started below.
const POLICY_VARIABLE: &str = "psexecutionpolicypreference";
/// The encoded-command parameter, lower case.
const ENCODED_PARAMETER: &str = "encodedcommand";
/// The usual abbreviation of [`ENCODED_PARAMETER`].
const ENCODED_ABBREVIATION: &str = "enc";
/// The policies a switch can set, lower case. An abbreviated policy parameter and the
/// process-scope variable count only when one of these follows them. `Default` and `Undefined`
/// are left out: they set no policy of their own, and `default` is a common word after other
/// tools' options.
const POLICY_NAMES: &[&str] =
    &["bypass", "unrestricted", "remotesigned", "allsigned", "restricted"];

/// What a finding is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A switch or cmdlet that sets an execution policy.
    Policy,
    /// The process-scope policy variable set to a policy.
    Environment,
    /// A command line that carries its script encoded.
    Encoded,
}

/// One override in a text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Hit {
    /// Byte offset of the first character.
    pub offset: usize,
    /// What it is.
    pub kind: Kind,
    /// The switch as written; for an abbreviation or the variable, with the policy name that
    /// follows it.
    pub text: String,
}

impl Hit {
    fn detail(&self) -> String {
        match self.kind {
            Kind::Policy => format!("execution-policy override `{}`", self.text),
            Kind::Environment => {
                format!("execution-policy override through the environment `{}`", self.text)
            }
            Kind::Encoded => format!("encoded PowerShell command `{}`", self.text),
        }
    }
}

/// Bytes that continue a switch or a command name.
fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

/// True when a word can start at `at`: at the start of the text, after a byte that is not part
/// of a word, or after the letter of a backslash escape (`"\n-ep"`, `'\t-ep'`).
fn starts_word(lower: &[u8], at: usize) -> bool {
    let Some(before) = at.checked_sub(1).map(|index| lower[index]) else { return true };
    !is_word(before)
        || (before.is_ascii_alphabetic() && at.checked_sub(2).is_some_and(|i| lower[i] == b'\\'))
}

/// True when `/` at `at` can introduce a parameter rather than continue a path or a URL.
fn starts_slash_switch(lower: &[u8], at: usize) -> bool {
    at.checked_sub(1).map(|index| lower[index]).is_none_or(|before| {
        before.is_ascii_whitespace() || matches!(before, b'"' | b'\'' | b'`' | b'(' | b'[' | b',')
    })
}

/// End (exclusive) of the word that starts at `from`.
fn word_end(lower: &[u8], from: usize) -> usize {
    from + lower[from..].iter().take_while(|&&byte| is_word(byte)).count()
}

/// The policy name that is the next word after `from`, as a byte range, when only bytes for
/// which `separator` holds come first.
fn policy_name_after(
    lower: &str,
    from: usize,
    separator: impl Fn(u8) -> bool,
) -> Option<(usize, usize)> {
    let bytes = lower.as_bytes();
    let start = from + bytes[from..].iter().take_while(|&&byte| separator(byte)).count();
    let end = word_end(bytes, start);
    POLICY_NAMES.contains(&&lower[start..end]).then_some((start, end))
}

/// What may stand between a switch and its value on one line: blanks, quotes, and the
/// separators between a parameter and its value (`:`, `=`, a comma between two arguments).
fn same_line_separator(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'"' | b'\'' | b'`' | b'\\' | b':' | b'=' | b',')
}

/// What may stand between the variable's name and its value: the same, and line breaks (an
/// argument list that rustfmt puts one per line). A bracket, an operator, a semicolon, or a
/// comment ends the search: `env_remove("…")` and a list of names set nothing.
fn assignment_separator(byte: u8) -> bool {
    same_line_separator(byte) || matches!(byte, b'\r' | b'\n')
}

/// The override that the parameter at `at` is, if it is one. `prefix` is the length of the
/// `-`, `--`, or `/` in front of the name.
fn switch_at(text: &str, lower: &str, at: usize, prefix: usize) -> Option<Hit> {
    let name_start = at + prefix;
    let name_end = word_end(lower.as_bytes(), name_start);
    let name = &lower[name_start..name_end];
    let single_dash = prefix == 1 && lower.as_bytes()[at] == b'-';
    let written = || text[at..name_end].to_owned();
    if name == POLICY_PARAMETER || (single_dash && name == POLICY_ALIAS) {
        return Some(Hit { offset: at, kind: Kind::Policy, text: written() });
    }
    if name == ENCODED_PARAMETER || (single_dash && name == ENCODED_ABBREVIATION) {
        return Some(Hit { offset: at, kind: Kind::Encoded, text: written() });
    }
    // PowerShell accepts any unambiguous prefix of a parameter name; `ex` is the shortest one
    // of the policy parameter. Alone it is too common elsewhere (`find -exec`, `set -ex`).
    if name.len() >= 2 && POLICY_PARAMETER.starts_with(name) {
        let (start, end) = policy_name_after(lower, name_end, same_line_separator)?;
        let text = format!("{} {}", written(), &text[start..end]);
        return Some(Hit { offset: at, kind: Kind::Policy, text });
    }
    None
}

/// The process-scope variable at `at` of the scanned text, if it is set to a policy name there.
/// The value is looked for in `source` (the same offsets): for Rust the scanned text holds only
/// the literals, and what stands between two literals decides whether they are a name and its
/// value.
fn variable_at(scanned: &str, lower: &str, source: &str, at: usize) -> Option<Hit> {
    let end = at + POLICY_VARIABLE.len();
    if !lower[at..].starts_with(POLICY_VARIABLE) || word_end(lower.as_bytes(), end) != end {
        return None;
    }
    let source_lower = source.to_ascii_lowercase();
    let (start, value_end) = policy_name_after(&source_lower, end, assignment_separator)?;
    let text = format!("{} {}", &scanned[at..end], &source[start..value_end]);
    Some(Hit { offset: at, kind: Kind::Environment, text })
}

/// Finds every override in `text` (see the module documentation for the patterns).
pub(crate) fn find_overrides(text: &str) -> Vec<Hit> {
    find_in(text, text)
}

/// Finds every override in `scanned`, a view of `source` with the same byte offsets.
fn find_in(scanned: &str, source: &str) -> Vec<Hit> {
    // ASCII lower case keeps every byte offset.
    let lower = scanned.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut hits = Vec::new();
    for (at, &byte) in bytes.iter().enumerate() {
        let hit = match byte {
            b'-' if starts_word(bytes, at) => {
                let dashes = if bytes.get(at + 1) == Some(&b'-') { 2 } else { 1 };
                switch_at(scanned, &lower, at, dashes)
            }
            b'/' if starts_slash_switch(bytes, at) => switch_at(scanned, &lower, at, 1),
            b's' if starts_word(bytes, at) && lower[at..].starts_with(POLICY_CMDLET) => {
                let end = at + POLICY_CMDLET.len();
                (word_end(bytes, end) == end).then(|| Hit {
                    offset: at,
                    kind: Kind::Policy,
                    text: scanned[at..end].to_owned(),
                })
            }
            b'p' if starts_word(bytes, at) => variable_at(scanned, &lower, source, at),
            _ => None,
        };
        hits.extend(hit);
    }
    hits
}

/// Applies rule 9 to one tracked file that is [`in_scope`].
pub(crate) fn check(path: &str, src: &str) -> Vec<Violation> {
    check_with(POLICY_ALLOW, path, src)
}

fn check_with(table: &[Allowed], path: &str, src: &str) -> Vec<Violation> {
    let entry = table.iter().find(|entry| entry.path == path);
    if entry.is_some_and(|entry| entry.lines.is_empty()) {
        return Vec::new();
    }
    let is_rust = text::extension(path).is_some_and(|ext| ext.eq_ignore_ascii_case("rs"));
    let hits = if is_rust {
        find_in(&Lexed::new(src).literals_joined(), src)
    } else {
        find_overrides(src)
    };
    let allowed_lines = entry.map_or(&[][..], |entry| entry.lines);
    let mut used = vec![false; allowed_lines.len()];
    let mut found = Vec::new();
    for hit in &hits {
        let line = lex::line_of(src, hit.offset);
        let line_text = src.lines().nth(line - 1).unwrap_or_default();
        match allowed_lines.iter().position(|pattern| line_text.contains(pattern)) {
            Some(index) => used[index] = true,
            None => found.push(Violation::error(Rule::PolicyOverride, path, line, hit.detail())),
        }
    }
    for (pattern, used) in allowed_lines.iter().zip(used) {
        if !used {
            let line = src.find(pattern).map_or(1, |at| lex::line_of(src, at));
            let detail = format!(
                "the POLICY_ALLOW line `{pattern}` holds no override in this file: remove the entry"
            );
            found.push(Violation::error(Rule::PolicyOverride, path, line, detail));
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hygiene::check_tree;
    use crate::hygiene::tests::{GITATTRIBUTES, fixture, rendered};

    /// The switches found in `text`, as written.
    fn found(text: &str) -> Vec<String> {
        find_overrides(text).into_iter().map(|hit| hit.text).collect()
    }

    /// What [`check`] reports for a Rust file.
    fn in_rust(src: &str) -> Vec<String> {
        rendered(&check("crates/x/src/a.rs", src))
    }

    #[test]
    fn every_spelling_of_an_override_is_found() {
        assert_eq!(
            found("powershell.exe -ExecutionPolicy Bypass -File x.ps1"),
            ["-ExecutionPolicy"]
        );
        assert_eq!(found("pwsh -NoProfile -ep RemoteSigned"), ["-ep"]);
        assert_eq!(
            found("Set-ExecutionPolicy -Scope Process Unrestricted"),
            ["Set-ExecutionPolicy"]
        );
        assert_eq!(found("pwsh -EncodedCommand RwBlAHQALQBEAGEAdABlAA=="), ["-EncodedCommand"]);
        assert_eq!(found("pwsh -enc RwBlAHQALQBEAGEAdABlAA=="), ["-enc"]);
        // With a value attached, and as the elements of an argument list.
        assert_eq!(found("-ExecutionPolicy:Bypass"), ["-ExecutionPolicy"]);
        assert_eq!(
            found(r#"["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"]"#),
            ["-ExecutionPolicy"]
        );
        assert_eq!(found("args = ['-ep', 'Bypass']"), ["-ep"]);
        // Module-qualified, and after a backslash escape in a string.
        assert_eq!(
            found(r"Microsoft.PowerShell.Security\Set-ExecutionPolicy Bypass"),
            ["Set-ExecutionPolicy"]
        );
        assert_eq!(found(r"echo 'x\n-ExecutionPolicy Bypass'"), ["-ExecutionPolicy"]);
        assert_eq!(found(r"printf '\t-ep\n'"), ["-ep"]);
    }

    #[test]
    fn kinds_and_offsets_are_reported() {
        let text =
            "one\npwsh -ep Bypass\npwsh -enc AAAA\n$env:PSExecutionPolicyPreference='Bypass'\n";
        let hits = find_overrides(text);
        assert_eq!(hits.len(), 3);
        assert_eq!((hits[0].kind, lex::line_of(text, hits[0].offset)), (Kind::Policy, 2));
        assert_eq!((hits[1].kind, lex::line_of(text, hits[1].offset)), (Kind::Encoded, 3));
        assert_eq!((hits[2].kind, lex::line_of(text, hits[2].offset)), (Kind::Environment, 4));
        assert_eq!(hits[0].detail(), "execution-policy override `-ep`");
        assert_eq!(hits[1].detail(), "encoded PowerShell command `-enc`");
        assert_eq!(
            hits[2].detail(),
            "execution-policy override through the environment `PSExecutionPolicyPreference Bypass`"
        );
    }

    #[test]
    fn letter_case_does_not_matter() {
        for text in [
            "-executionpolicy bypass",
            "-EXECUTIONPOLICY BYPASS",
            "-eXeCuTiOnPoLiCy Bypass",
            "-EP Bypass",
            "-Ep Bypass",
            "set-executionpolicy bypass",
            "SET-EXECUTIONPOLICY Bypass",
            "-encodedcommand AAAA",
            "-ENCODEDCOMMAND AAAA",
            "-ENC AAAA",
            "-Enc AAAA",
            "-EX BYPASS",
            "$ENV:PSEXECUTIONPOLICYPREFERENCE = 'BYPASS'",
            "$env:psexecutionpolicypreference='remotesigned'",
        ] {
            assert_eq!(find_overrides(text).len(), 1, "{text}");
        }
    }

    #[test]
    fn an_abbreviated_switch_counts_when_a_policy_name_follows() {
        assert_eq!(found("powershell -ex bypass -file x.ps1"), ["-ex bypass"]);
        assert_eq!(found("powershell -exec Bypass"), ["-exec Bypass"]);
        assert_eq!(found("pwsh -Execution:Unrestricted"), ["-Execution Unrestricted"]);
        assert_eq!(found("pwsh -ExecutionPolic=AllSigned"), ["-ExecutionPolic AllSigned"]);
        assert_eq!(found(r#"["-ex", "Bypass", "-NoLogo"]"#), ["-ex Bypass"]);
        assert_eq!(found(r#"powershell -exe \"RemoteSigned\""#), ["-exe RemoteSigned"]);
        for name in POLICY_NAMES {
            assert_eq!(find_overrides(&format!("pwsh -exec {name}")).len(), 1, "{name}");
        }
        // The same letters as another tool's option, or with no policy name behind them.
        for text in [
            "find . -name '*.tmp' -exec rm {} \\;",
            "set -ex",
            "set -ex\ndefault=1\n",
            "bash -ex script.sh",
            "pwsh -ex $policy",
            "pwsh -ex bypassed",
            "tool -exe default.exe",
            "-e bypass",
        ] {
            assert_eq!(found(text), Vec::<String>::new(), "{text}");
        }
    }

    #[test]
    fn the_other_parameter_prefixes_of_powershell_are_found_for_the_long_names() {
        assert_eq!(found("pwsh --ExecutionPolicy Bypass"), ["--ExecutionPolicy"]);
        assert_eq!(found("powershell /ExecutionPolicy Bypass"), ["/ExecutionPolicy"]);
        assert_eq!(found(r#""/EncodedCommand", "AAAA""#), ["/EncodedCommand"]);
        assert_eq!(found("pwsh --encodedcommand AAAA"), ["--encodedcommand"]);
        assert_eq!(found("powershell /ex Bypass"), ["/ex Bypass"]);
        // The short names are too short to tell from a path or another tool's long option.
        for text in [
            "tool --ep 3",
            "tool --enc aes",
            "cd /ep",
            "cd /enc",
            "docs/executionpolicy.md",
            "https://example.com/ExecutionPolicy",
            "C:/EncodedCommand/x",
            "---ExecutionPolicy",
        ] {
            assert_eq!(found(text), Vec::<String>::new(), "{text}");
        }
    }

    #[test]
    fn words_that_only_contain_a_pattern_are_not_findings() {
        for text in [
            "Get-ExecutionPolicy -List",
            "$env:PSExecutionPolicyPreference",
            "\"PSExecutionPolicyPreference\",",
            "(\"executionpolicy\", 2, true), (\"ep\", 2, true)",
            "see about_Execution_Policies",
            "Out-File -Encoding utf8",
            "certutil -encode in out",
            "ffmpeg -enc_time_base 1",
            "tool -ep-size 4 -enc-key k",
            "step-ep",
            "re-enc x",
            "x-ExecutionPolicy",
            "Reset-ExecutionPolicy",
            "Set-ExecutionPolicyScope",
            "-ExecutionPolicyPreference",
            "-epsilon 0.1",
            "set -e",
            "sh -ec 'true'",
            "let x = a - ep;",
            "MyPSExecutionPolicyPreference=Bypass",
            "PSExecutionPolicyPreferences=Bypass",
        ] {
            assert_eq!(found(text), Vec::<String>::new(), "{text}");
        }
    }

    /// COMMON.md: the process-scope policy set through the environment is an override like the
    /// switch, in every shell and configuration format.
    #[test]
    fn setting_the_process_scope_variable_is_found() {
        for (text, expected) in [
            ("$env:PSExecutionPolicyPreference = 'Bypass'", "PSExecutionPolicyPreference Bypass"),
            (
                "$Env:PSExecutionPolicyPreference=\"RemoteSigned\"",
                "PSExecutionPolicyPreference RemoteSigned",
            ),
            ("set PSExecutionPolicyPreference=Bypass", "PSExecutionPolicyPreference Bypass"),
            (
                "set \"PSExecutionPolicyPreference=Unrestricted\"",
                "PSExecutionPolicyPreference Unrestricted",
            ),
            ("export PSExecutionPolicyPreference=Bypass", "PSExecutionPolicyPreference Bypass"),
            (
                "PSExecutionPolicyPreference=Bypass pwsh -File x.ps1",
                "PSExecutionPolicyPreference Bypass",
            ),
            (
                "[Environment]::SetEnvironmentVariable('PSExecutionPolicyPreference', 'Bypass', 'Process')",
                "PSExecutionPolicyPreference Bypass",
            ),
            (
                "Set-Item Env:PSExecutionPolicyPreference Bypass",
                "PSExecutionPolicyPreference Bypass",
            ),
            (
                "env:\n  PSExecutionPolicyPreference: AllSigned\n",
                "PSExecutionPolicyPreference AllSigned",
            ),
            (
                "{ \"PSExecutionPolicyPreference\": \"Bypass\" }",
                "PSExecutionPolicyPreference Bypass",
            ),
            (
                "PSExecutionPolicyPreference = \"Restricted\"",
                "PSExecutionPolicyPreference Restricted",
            ),
        ] {
            assert_eq!(found(text), [expected], "{text}");
        }
        // In Rust: an `env` call and an environment map, also one argument per line.
        let expected = ["crates/x/src/a.rs:1: policy-override: execution-policy override through \
                         the environment `PSExecutionPolicyPreference Bypass`"];
        assert_eq!(in_rust("cmd.env(\"PSExecutionPolicyPreference\", \"Bypass\");\n"), expected);
        assert_eq!(
            in_rust("let env = [(\"PSExecutionPolicyPreference\", \"Bypass\")];\n"),
            expected
        );
        assert_eq!(
            in_rust("cmd.env(\n    \"PSExecutionPolicyPreference\",\n    \"Bypass\",\n);\n"),
            ["crates/x/src/a.rs:2: policy-override: execution-policy override through the \
              environment `PSExecutionPolicyPreference Bypass`"]
        );
    }

    /// Removing an inherited override, or reading it, is what a harness must do: legal.
    #[test]
    fn removing_or_reading_the_process_scope_variable_is_legal() {
        for text in [
            "Remove-Item Env:PSExecutionPolicyPreference -ErrorAction SilentlyContinue",
            "$env:PSExecutionPolicyPreference = $null",
            "set PSExecutionPolicyPreference=",
            "unset PSExecutionPolicyPreference",
            "env -u PSExecutionPolicyPreference pwsh -File x.ps1",
            "'policy=' + $env:PSExecutionPolicyPreference + '.'",
            "PSExecutionPolicyPreference=Undefined",
            "PSExecutionPolicyPreference=Default",
        ] {
            assert_eq!(found(text), Vec::<String>::new(), "{text}");
        }
        for src in [
            "command.env_remove(\"PSExecutionPolicyPreference\");\ncommand.arg(\"Bypass\");\n",
            "const P: &str = \"PSExecutionPolicyPreference\";\nconst Q: &str = \"Bypass\";\n",
            "for name in [\n    \"PSExecutionPolicyPreference\",\n    // Inherited.\n    \"Bypass\",\n] {}\n",
            "for name in [\"PSExecutionPolicyPreference\", \"PSModulePath\"] {}\n",
            "/// Never set PSExecutionPolicyPreference = Bypass.\nfn f() {}\n",
        ] {
            assert_eq!(in_rust(src), Vec::<String>::new(), "{src}");
        }
    }

    #[test]
    fn source_and_script_files_are_in_scope() {
        for path in [
            "benchmarks/src/machine.rs",
            "scripts/build.ps1",
            "scripts/Tools.PSM1",
            "scripts/module.psd1",
            "shell/init.cmd",
            "shell/init.bat",
            "shell/console.sh",
            "shell/console.bash",
            "shell/console.zsh",
            "shell/console.fish",
            "Cargo.toml",
            ".github/workflows/ci.yml",
            ".github/workflows/ci.yaml",
            "benchmarks/baselines/windows/m.json",
        ] {
            assert!(in_scope(path, b""), "{path}");
        }
        // A script without an extension is known by its first line.
        assert!(in_scope("scripts/cargo-slot", b"#!/usr/bin/env bash\n"));
        assert!(!in_scope("scripts/cargo-slot", b"exec pwsh\n"));
    }

    #[test]
    fn markdown_and_other_documents_are_not_in_scope() {
        for path in [
            "docs/decisions/ADR-008-shell-integration.md",
            "docs/progress/STATUS.md",
            "docs/progress/wp/M1-25.brief.md",
            "CLAUDE.md",
            "README.MD",
            "fixtures/notes.txt",
            "Cargo.lock",
            "proto/console/v1/ipc.proto",
            "LICENSE",
        ] {
            assert!(!in_scope(path, b"# Console\n"), "{path}");
        }
    }

    #[test]
    fn the_owners_configuration_is_never_in_scope() {
        for path in [
            ".claude/settings.json",
            ".claude/settings.local.json",
            ".claude/hooks/guard.ps1",
            ".claude/hooks/run.sh",
        ] {
            assert!(!in_scope(path, b"#!/bin/sh\n"), "{path}");
        }
        // Only that directory: a `.claude` elsewhere in a name is an ordinary path.
        assert!(in_scope("tools/.claude/x.ps1", b""));
        assert!(in_scope("x.claude/y.json", b""));
    }

    #[test]
    fn a_script_reports_every_override_at_its_line() {
        let script = "# setup\nSet-ExecutionPolicy -Scope Process Bypass\n\n\
                      powershell.exe -NoProfile -ExecutionPolicy Bypass -EncodedCommand $text\n";
        assert_eq!(
            rendered(&check("scripts/setup.ps1", script)),
            [
                "scripts/setup.ps1:2: policy-override: execution-policy override `Set-ExecutionPolicy`",
                "scripts/setup.ps1:4: policy-override: encoded PowerShell command `-EncodedCommand`",
                "scripts/setup.ps1:4: policy-override: execution-policy override `-ExecutionPolicy`",
            ]
        );
        assert!(check("scripts/setup.ps1", "pwsh -NoProfile -File x.ps1\n").is_empty());
        // Outside Rust the whole text is read, comments included.
        assert_eq!(check("scripts/run", "#!/bin/sh\n# not: pwsh -ep Bypass\n").len(), 1);
        let settings = r#"{ "args": ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", "x"] }"#;
        assert_eq!(check("tools/settings.json", settings).len(), 1);
        let workflow = "steps:\n  - run: powershell -ep Bypass -File build.ps1\n";
        assert_eq!(
            rendered(&check(".github/workflows/ci.yml", workflow)),
            [".github/workflows/ci.yml:2: policy-override: execution-policy override `-ep`"]
        );
    }

    #[test]
    fn rust_is_read_in_string_literals_only() {
        let src = "/// Never pass `-ExecutionPolicy Bypass` or `-enc`.\n\
                   // Command::new(\"pwsh\").args([\"-ep\", \"Bypass\"]);\n\
                   fn f(a: i32, ep: i32, enc: i32) -> i32 { a -ep + -enc }\n\
                   const ARGS: [&str; 2] = [\"-NoProfile\", \"-File\"];\n";
        assert_eq!(check("crates/x/tests/t.rs", src), Vec::new());

        let src = "fn f() {\n    command.args([\n        \"-NoLogo\",\n        \
                   \"-ExecutionPolicy\",\n        \"Bypass\",\n    ]);\n}\n";
        assert_eq!(
            rendered(&check("crates/x/tests/t.rs", src)),
            [
                "crates/x/tests/t.rs:4: policy-override: execution-policy override `-ExecutionPolicy`"
            ]
        );
    }

    #[test]
    fn rust_arguments_on_consecutive_lines_are_read_as_one_list() {
        // rustfmt puts one argument per line; the abbreviation and its value are still a pair.
        let src = "const A: &[&str] = &[\n    \"-ex\", // policy\n    \"Bypass\",\n];\n";
        assert_eq!(
            in_rust(src),
            ["crates/x/src/a.rs:2: policy-override: execution-policy override `-ex Bypass`"]
        );
        // A script in a raw string is read line by line, like a script file.
        let src = "const S: &str = r#\"\nset -ex\ndefault=1\npwsh -enc $x\n\"#;\n";
        assert_eq!(
            in_rust(src),
            ["crates/x/src/a.rs:4: policy-override: encoded PowerShell command `-enc`"]
        );
    }

    const TABLE: &[Allowed] = &[
        Allowed { path: "tools/rule.rs", lines: &[], reason: "the rule" },
        Allowed {
            path: "scripts/strict.ps1",
            lines: &["-ExecutionPolicy Restricted", "pwsh -enc $data"],
            reason: "stricter",
        },
    ];

    #[test]
    fn the_allow_list_matches_exact_paths_and_exact_lines() {
        let script = "pwsh -ExecutionPolicy Bypass -File a.ps1\n\
                      pwsh -ExecutionPolicy Restricted -File a.ps1\n\
                      pwsh -enc $data\n";
        // A whole-file entry: the rule's own source is silent.
        assert_eq!(check_with(TABLE, "tools/rule.rs", "x(\"-ExecutionPolicy\")"), Vec::new());
        // A line entry allows its lines and nothing else in the file.
        assert_eq!(
            rendered(&check_with(TABLE, "scripts/strict.ps1", script)),
            ["scripts/strict.ps1:1: policy-override: execution-policy override `-ExecutionPolicy`"]
        );
        // Paths are exact: no prefix, no neighbour, no other directory.
        for path in ["scripts/strict.ps1.bak", "other/scripts/strict.ps1", "tools/rule.rs/x.ps1"] {
            assert_eq!(check_with(TABLE, path, script).len(), 3, "{path}");
        }
        assert_eq!(check_with(TABLE, "tools/rule.rs.ps1", script).len(), 3);
        // Every finding is an error: there is no warning tier.
        assert!(
            check_with(TABLE, "scripts/other.ps1", script)
                .iter()
                .all(|v| v.severity == crate::hygiene::Severity::Error)
        );
    }

    #[test]
    fn an_allow_list_line_without_an_override_is_reported() {
        let script =
            "pwsh -ExecutionPolicy Restricted -File a.ps1\n# the encoded line was removed\n";
        assert_eq!(
            rendered(&check_with(TABLE, "scripts/strict.ps1", script)),
            [
                "scripts/strict.ps1:1: policy-override: the POLICY_ALLOW line `pwsh -enc $data` holds \
              no override in this file: remove the entry"
            ]
        );
    }

    #[test]
    fn the_real_allow_list_is_exact_and_explained() {
        for entry in POLICY_ALLOW {
            assert!(!entry.reason.trim().is_empty(), "{} needs a reason", entry.path);
            assert!(!entry.path.ends_with('/') && !entry.path.contains('*'), "{}", entry.path);
            assert!(entry.lines.iter().all(|line| !line.trim().is_empty()), "{}", entry.path);
        }
        // Only the rule's own source is allowed as a whole file.
        let whole: Vec<&str> =
            POLICY_ALLOW.iter().filter(|e| e.lines.is_empty()).map(|e| e.path).collect();
        assert_eq!(whole, ["xtask/src/hygiene/policy.rs"]);
        // The places of WP M1-25 and every other path are under the rule.
        for path in [
            "benchmarks/src/machine.rs",
            "crates/console-ui/tests/blocks_demo.rs",
            "crates/console-wsl/tests/system.rs",
            "crates/console-shell/tests/live/rekey.rs",
            "scripts/cargo-slot.ps1",
            "xtask/src/hygiene.rs",
            "xtask/src/hygiene/lex.rs",
        ] {
            assert_eq!(check(path, "x(\"-ExecutionPolicy\", \"Bypass\")").len(), 1, "{path}");
        }
        // An allowed file is allowed only on its lines.
        let other_line = "x(\"-ExecutionPolicy\", \"Bypass\")\n";
        let inject = check("crates/console-shell/src/inject.rs", other_line);
        assert!(inject.iter().any(|v| v.detail == "execution-policy override `-ExecutionPolicy`"));
    }

    /// Rule 9 over a tree: source and script files are read, documents and the machine owner's
    /// configuration are not, and only the rule's own source is silent.
    #[test]
    fn policy_overrides_are_found_in_code_and_scripts_only() {
        let launch = b"pwsh -NoProfile -ExecutionPolicy Bypass -File x.ps1\n";
        let (dir, files) = fixture(&[
            (".gitattributes", GITATTRIBUTES.as_bytes()),
            ("scripts/build.ps1", launch),
            ("scripts/run", b"#!/usr/bin/env bash\nexec pwsh -ep Bypass -File run.ps1\n"),
            ("scripts/data", launch),
            ("scripts/env.ps1", b"# setup\n$env:PSExecutionPolicyPreference = 'Bypass'\n"),
            ("tools/hooks.json", b"{ \"args\": [\"-NoProfile\", \"-EncodedCommand\", \"AAAA\"] }\n"),
            ("crates/console-wsl/tests/system.rs", b"/// Not `-ExecutionPolicy Bypass`.\nfn f() {\n    run(&[\n        \"-NoLogo\",\n        \"-ex\",\n        \"Bypass\",\n    ]);\n}\n"),
            ("crates/console-wsl/src/lib.rs", b"//! Runs under the machine's policy; never `Set-ExecutionPolicy`.\nfn f(c: &mut C) { c.env_remove(\"PSExecutionPolicyPreference\"); }\n"),
            // Documents may discuss the switch.
            ("docs/decisions/ADR-008.md", launch),
            ("docs/notes.txt", launch),
            // The machine owner's configuration is not the repository's code.
            (".claude/settings.json", b"{ \"args\": [\"-NoProfile\", \"-ExecutionPolicy\", \"Bypass\"] }\n"),
            (".claude/hooks/guard.ps1", b"Set-ExecutionPolicy -Scope Process Bypass\n"),
            // The rule's own source spells what it looks for; its neighbours do not.
            ("xtask/src/hygiene/policy.rs", b"const P: &str = \"-ExecutionPolicy\";\n"),
            ("xtask/src/hygiene/lex.rs", b"const P: &str = \"-ExecutionPolicy\";\n"),
        ]);
        assert_eq!(
            rendered(&check_tree(dir.path(), &files)),
            [
                "crates/console-wsl/tests/system.rs:5: policy-override: execution-policy override `-ex Bypass`",
                "scripts/build.ps1:1: policy-override: execution-policy override `-ExecutionPolicy`",
                "scripts/env.ps1:2: policy-override: execution-policy override through the environment `PSExecutionPolicyPreference Bypass`",
                "scripts/run:2: policy-override: execution-policy override `-ep`",
                "tools/hooks.json:1: policy-override: encoded PowerShell command `-EncodedCommand`",
                "xtask/src/hygiene/lex.rs:1: policy-override: execution-policy override `-ExecutionPolicy`",
            ]
        );
    }
}

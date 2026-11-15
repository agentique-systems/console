//! Rule 9: nothing in the repository overrides PowerShell's execution policy (STATUS F-53;
//! ADR-008 Amendment B "the product never passes a policy switch"; `docs/progress/wp/COMMON.md`
//! "Never tune anything against the machine's security software").
//!
//! The execution policy belongs to the owner of the machine. A tool or a test that needs a
//! script runs it under that policy and prints `SKIP: <reason>` when the policy refuses; it
//! never starts PowerShell with a switch that sets another policy, and never hides the script
//! in an encoded command line.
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
//! | the encoded-command parameter, with `-`, `--`, or `/` in front | `-EncodedCommand` |
//! | its usual abbreviation, with one `-` | `-enc` |
//!
//! A pattern must be a whole word: `Get-ExecutionPolicy`, `-Encoding`, `-encode`, `step-ep`,
//! and `find -exec rm` are not findings. `-enc` is also how a script could abbreviate a
//! cmdlet's `-Encoding`; spell that parameter out.
//!
//! # What is NOT found, and stays a review matter
//!
//! - the shortest encoded-command spellings `-e` and `-ec`, and an abbreviated policy switch
//!   whose value is on another line of a script or is not a literal policy name (`set -e` and
//!   `set -ex` are everywhere in shell scripts);
//! - the environment variable `PSExecutionPolicyPreference` (naming it is how a harness removes
//!   an inherited override, which is wanted);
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

/// What hygiene does with the findings in a listed path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Allowance {
    /// The rule's own source and tests, which must spell what they look for: not reported.
    Own,
    /// Hygiene cannot tell a switch that is data from one that is passed to a process: listed
    /// as one warning per file, with this reason, for the reviewer and the lead.
    Review(&'static str),
}

/// The only paths that may spell an override. An entry that ends in `/` is a directory prefix;
/// any other entry is one file. Remove an entry together with the last switch in its file.
pub(crate) const POLICY_ALLOW: &[(&str, Allowance)] = &[
    // The rule's own source and tests: the patterns, and fixtures that contain them.
    ("xtask/src/hygiene/", Allowance::Own),
    ("xtask/src/hygiene.rs", Allowance::Own),
    // Product code that reads the launch arguments a *user* configured, to decide whether a
    // session can be integrated. Its unit tests feed it these spellings as data and assert that
    // Console adds none (ADR-008 Amendment B).
    (
        "crates/console-shell/src/inject.rs",
        Allowance::Review(
            "data for the classifier of a user's launch arguments; Console must never add one \
             (ADR-008 Amendment B)",
        ),
    ),
    // Not in the brief of WP M1-25 and outside its paths; reported there for the lead to decide.
    // These tests start a real PowerShell with a policy switch standing in for a user's own
    // argument.
    (
        "crates/console-shell/tests/live/powershell.rs",
        Allowance::Review(
            "live tests start PowerShell with a policy switch as the user's argument; pending \
             the lead's decision (WP M1-25 report)",
        ),
    ),
    (
        "crates/console-shell/tests/live/rekey.rs",
        Allowance::Review(
            "live tests start PowerShell with a policy switch as the user's argument; pending \
             the lead's decision (WP M1-25 report)",
        ),
    ),
    // A real override that WP M1-25 could not remove: `scripts/` is the lead's.
    (
        "scripts/cargo-slot",
        Allowance::Review(
            "the Git Bash wrapper still overrides the machine's policy; contract change \
             requested (WP M1-25 report)",
        ),
    ),
];

/// The allowance that `table` (in the form of [`POLICY_ALLOW`]) grants to a repository-relative
/// path, if any.
fn allowance_in(table: &[(&str, Allowance)], path: &str) -> Option<Allowance> {
    table
        .iter()
        .find(
            |(entry, _)| {
                if entry.ends_with('/') { path.starts_with(entry) } else { path == *entry }
            },
        )
        .map(|&(_, allowance)| allowance)
}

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
/// The encoded-command parameter, lower case.
const ENCODED_PARAMETER: &str = "encodedcommand";
/// The usual abbreviation of [`ENCODED_PARAMETER`].
const ENCODED_ABBREVIATION: &str = "enc";
/// The policies a switch can set, lower case. An abbreviated policy parameter counts only when
/// one of these follows it. `Default` and `Undefined` are left out: they set no policy of
/// their own, and `default` is a common word after other tools' options.
const POLICY_NAMES: &[&str] =
    &["bypass", "unrestricted", "remotesigned", "allsigned", "restricted"];

/// What a finding is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A switch or cmdlet that sets an execution policy.
    Policy,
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
    /// The switch as written; for an abbreviation, with the policy name that follows it.
    pub text: String,
}

impl Hit {
    fn detail(&self) -> String {
        match self.kind {
            Kind::Policy => format!("execution-policy override `{}`", self.text),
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

/// The policy name that is the next word after `from` on the same line, as a byte range.
/// Blanks, quotes, and the separators between a parameter and its value (`:`, `=`, a comma
/// between two arguments of a list) may come first.
fn policy_name_after(lower: &str, from: usize) -> Option<(usize, usize)> {
    let bytes = lower.as_bytes();
    let skipped = bytes[from..]
        .iter()
        .take_while(|&&byte| {
            matches!(byte, b' ' | b'\t' | b'"' | b'\'' | b'`' | b'\\' | b':' | b'=' | b',')
        })
        .count();
    let start = from + skipped;
    let end = word_end(bytes, start);
    POLICY_NAMES.contains(&&lower[start..end]).then_some((start, end))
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
        let (start, end) = policy_name_after(lower, name_end)?;
        let text = format!("{} {}", written(), &text[start..end]);
        return Some(Hit { offset: at, kind: Kind::Policy, text });
    }
    None
}

/// Finds every override in `text` (see the module documentation for the patterns).
pub(crate) fn find_overrides(text: &str) -> Vec<Hit> {
    // ASCII lower case keeps every byte offset.
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut hits = Vec::new();
    for (at, &byte) in bytes.iter().enumerate() {
        let hit = match byte {
            b'-' if starts_word(bytes, at) => {
                let dashes = if bytes.get(at + 1) == Some(&b'-') { 2 } else { 1 };
                switch_at(text, &lower, at, dashes)
            }
            b'/' if starts_slash_switch(bytes, at) => switch_at(text, &lower, at, 1),
            b's' if starts_word(bytes, at) && lower[at..].starts_with(POLICY_CMDLET) => {
                let end = at + POLICY_CMDLET.len();
                (word_end(bytes, end) == end).then(|| Hit {
                    offset: at,
                    kind: Kind::Policy,
                    text: text[at..end].to_owned(),
                })
            }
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

fn check_with(table: &[(&str, Allowance)], path: &str, src: &str) -> Vec<Violation> {
    let allowance = allowance_in(table, path);
    if allowance == Some(Allowance::Own) {
        return Vec::new();
    }
    let is_rust = text::extension(path).is_some_and(|ext| ext.eq_ignore_ascii_case("rs"));
    let hits = if is_rust {
        find_overrides(&Lexed::new(src).literals_joined())
    } else {
        find_overrides(src)
    };
    let Some(first) = hits.first() else { return Vec::new() };
    match allowance {
        Some(Allowance::Review(reason)) => {
            let lines: Vec<String> =
                hits.iter().map(|hit| lex::line_of(src, hit.offset).to_string()).collect();
            let detail =
                format!("{} switch(es) on line(s) {}: {reason}", hits.len(), lines.join(", "));
            let line = lex::line_of(src, first.offset);
            vec![Violation::warning(Rule::PolicyOverride, path, line, detail)]
        }
        _ => hits
            .iter()
            .map(|hit| {
                let line = lex::line_of(src, hit.offset);
                Violation::error(Rule::PolicyOverride, path, line, hit.detail())
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hygiene::Severity;

    /// The switches found in `text`, as written.
    fn found(text: &str) -> Vec<String> {
        find_overrides(text).into_iter().map(|hit| hit.text).collect()
    }

    fn rendered(violations: &[Violation]) -> Vec<String> {
        violations.iter().map(ToString::to_string).collect()
    }

    /// The allowance that the real [`POLICY_ALLOW`] grants to `path`.
    fn allowance_of(path: &str) -> Option<Allowance> {
        allowance_in(POLICY_ALLOW, path)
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
        let text = "one\npwsh -ep Bypass\npwsh -enc AAAA\n";
        let hits = find_overrides(text);
        assert_eq!(hits.len(), 2);
        assert_eq!((hits[0].kind, lex::line_of(text, hits[0].offset)), (Kind::Policy, 2));
        assert_eq!((hits[1].kind, lex::line_of(text, hits[1].offset)), (Kind::Encoded, 3));
        assert_eq!(hits[0].detail(), "execution-policy override `-ep`");
        assert_eq!(hits[1].detail(), "encoded PowerShell command `-enc`");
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
        ] {
            assert_eq!(found(text), Vec::<String>::new(), "{text}");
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
                "scripts/setup.ps1:4: policy-override: execution-policy override `-ExecutionPolicy`",
                "scripts/setup.ps1:4: policy-override: encoded PowerShell command `-EncodedCommand`",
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
            rendered(&check("crates/x/src/a.rs", src)),
            ["crates/x/src/a.rs:2: policy-override: execution-policy override `-ex Bypass`"]
        );
        // A script in a raw string is read line by line, like a script file.
        let src = "const S: &str = r#\"\nset -ex\ndefault=1\npwsh -enc $x\n\"#;\n";
        assert_eq!(
            rendered(&check("crates/x/src/a.rs", src)),
            ["crates/x/src/a.rs:4: policy-override: encoded PowerShell command `-enc`"]
        );
    }

    const TABLE: &[(&str, Allowance)] = &[
        ("tools/rule/", Allowance::Own),
        ("tools/rule.rs", Allowance::Own),
        ("scripts/wrapper", Allowance::Review("pending")),
    ];

    #[test]
    fn the_allow_list_matches_directories_by_prefix_and_files_exactly() {
        assert_eq!(allowance_in(TABLE, "tools/rule/policy.rs"), Some(Allowance::Own));
        assert_eq!(allowance_in(TABLE, "tools/rule.rs"), Some(Allowance::Own));
        assert_eq!(allowance_in(TABLE, "scripts/wrapper"), Some(Allowance::Review("pending")));
        // A file entry does not cover its neighbours.
        assert_eq!(allowance_in(TABLE, "scripts/wrapper.ps1"), None);
        assert_eq!(allowance_in(TABLE, "tools/rule.rs.bak"), None);
        assert_eq!(allowance_in(TABLE, "tools/rules/x.rs"), None);
        assert_eq!(allowance_in(TABLE, "other/tools/rule/x.rs"), None);
    }

    #[test]
    fn allow_listed_paths_are_silent_or_listed_for_review() {
        let script = "pwsh -ExecutionPolicy Bypass -File a.ps1\n\npwsh -enc $x\n";
        assert_eq!(check_with(TABLE, "tools/rule/fixture.ps1", script), Vec::new());
        assert_eq!(check_with(TABLE, "scripts/other", script).len(), 2);

        let listed = check_with(TABLE, "scripts/wrapper", script);
        assert_eq!(
            rendered(&listed),
            ["scripts/wrapper:1: policy-override: 2 switch(es) on line(s) 1, 3: pending"]
        );
        assert_eq!(listed[0].severity, Severity::Warning);
        // Nothing to review: nothing is listed.
        assert_eq!(check_with(TABLE, "scripts/wrapper", "exec pwsh -File a.ps1\n"), Vec::new());
    }

    #[test]
    fn the_rule_allows_its_own_source_and_nothing_else_silently() {
        assert_eq!(allowance_of("xtask/src/hygiene/policy.rs"), Some(Allowance::Own));
        assert_eq!(allowance_of("xtask/src/hygiene.rs"), Some(Allowance::Own));
        let own: Vec<&str> = POLICY_ALLOW
            .iter()
            .filter(|(_, allowance)| *allowance == Allowance::Own)
            .map(|(entry, _)| *entry)
            .collect();
        assert_eq!(own, ["xtask/src/hygiene/", "xtask/src/hygiene.rs"]);
        // The three places of WP M1-25 are under the rule, like every other path.
        for path in [
            "benchmarks/src/machine.rs",
            "crates/console-ui/tests/blocks_demo.rs",
            "crates/console-wsl/tests/system.rs",
            "scripts/cargo-slot.ps1",
            "xtask/src/ci.rs",
        ] {
            assert_eq!(allowance_of(path), None, "{path}");
            assert_eq!(check(path, "x(\"-ExecutionPolicy\", \"Bypass\")").len(), 1, "{path}");
        }
        for (entry, allowance) in POLICY_ALLOW {
            if let Allowance::Review(reason) = allowance {
                assert!(!reason.trim().is_empty(), "{entry} needs a reason");
            }
        }
    }
}

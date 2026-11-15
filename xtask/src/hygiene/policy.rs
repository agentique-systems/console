//! Rule 9: nothing in the repository overrides PowerShell's execution policy (STATUS F-53;
//! ADR-008 Amendment B "the product never passes a policy switch"; `docs/progress/wp/COMMON.md`
//! "Never override the machine's PowerShell execution policy"), and nothing starts a process
//! through WMI (spec §6.8, §12.3; see "WMI process creation" below).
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
//! as a string), so doc comments may discuss it too; for WMI process creation code is read as
//! well, comments are not. In every other file the whole text is read, comments included.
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
//! # WMI process creation
//!
//! Spec §6.8: "Console MUST NOT use process-creation techniques commonly associated with
//! malware (for example WMI `Win32_Process.Create`)"; §12.3. Each word must stand alone
//! (`Win32_Processor`, `Win32_ProcessStartup`, `CreateProcessW`, and `File::create_new` are
//! other words), and the method `Create` counts only where something calls it:
//!
//! | Pattern | Example |
//! |---|---|
//! | the class `Win32_Process`, any letter case, with a call of `Create` at most 8 lines before or after it | `Invoke-CimMethod -ClassName Win32_Process -MethodName Create`, `$p = [wmiclass]'Win32_Process'` and then `$p.Create($line)`, `BSTR::from("Win32_Process")` near `BSTR::from("Create")`, `wmic path win32_process call create` |
//! | `wmic`, any letter case, followed within 8 lines by `call create` | `wmic process call create "cmd.exe"`, `Command::new("wmic")` and on the next line `.args(["process", "call", "create", …])` |
//!
//! A call of `Create` is `.Create` (this letter case: `.create(true)` is Rust's
//! `OpenOptions`), `Create` quoted on its own (`"Create"`, `'create'`), `Create` after
//! `-MethodName` or `-Name`, or `create` after `call`; between a parameter or `call` and the
//! name may stand blanks, line breaks, quotes, `:`, `=`, and `,`. Reading process information
//! (`Get-CimInstance Win32_Process`) is not a finding, nor is the word `create` in other
//! places near it (`File::create(…)`, `# create a report`). A finding is reported under the
//! rule id `policy-override` and may stay only where an override may stay (next section):
//! test data that asserts that the rule finds it.
//!
//! # Where an override may stay
//!
//! Only in [`POLICY_ALLOW`]: an exact path, and in it the exact lines (each known by a text the
//! line contains), each entry with its reason. The rule's own source instead marks the regions
//! that spell its patterns ([`Scope::Marked`]). Everything else is an error, and so is a stale
//! entry: a listed line or a marked region that no longer holds an override, and an entry whose
//! file is no longer tracked, no longer in the working tree, or no longer read by this rule
//! (remove or update the entry with the line or the file).
//!
//! # What is NOT found, and stays a review matter
//!
//! - the shortest encoded-command spellings `-e` and `-ec`, and an abbreviated policy switch
//!   whose value is on another line of a script or is not a literal policy name (`set -e` and
//!   `set -ex` are everywhere in shell scripts);
//! - the process-scope variable set to a value that is not a literal policy name (a variable,
//!   a constant, `format!`);
//! - a switch built at run time (`format!`, concatenation, a variable);
//! - a WMI class or method name built at run time, the class and the call more than 8 lines
//!   apart, a method call spelled `.create` or `.CREATE`, and process creation through other
//!   WMI classes or other COM objects.

use std::fs;
use std::io::Read as _;
use std::path::Path;

use super::lex::{self, Lexed};
use super::{Rule, Violation, text};

/// Extensions of the files this rule reads, compared without regard to case: Rust sources,
/// PowerShell, `cmd`, POSIX shell, Python, and Windows Script Host scripts, and the
/// configuration formats that carry launch lines (manifests, CI workflows, tool settings).
pub(crate) const SCANNED_EXTENSIONS: &[&str] = &[
    "rs", "ps1", "psm1", "psd1", "cmd", "bat", "sh", "bash", "zsh", "fish", "py", "js", "vbs",
    "wsf", "toml", "yml", "yaml", "json",
];

/// The directory this rule never reads: the machine owner's configuration (see the module
/// documentation).
pub(crate) const OWNER_CONFIGURATION: &str = ".claude/";

/// Where in its file an entry of [`POLICY_ALLOW`] allows an override.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scope {
    /// The lines that contain one of these texts (compared exactly, letter case included).
    /// Each text must name a line that holds an override.
    Lines(&'static [&'static str]),
    /// The lines from a line that contains [`REGION_START`] to the next line that contains
    /// [`REGION_END`]. Each region must hold an override, and the file must have one. Only for
    /// the rule's own source, which must spell the patterns it looks for.
    Marked,
}

/// One entry of [`POLICY_ALLOW`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Allowed {
    /// The repository-relative path of one file, compared exactly.
    pub path: &'static str,
    /// Where in that file an override may stand.
    pub scope: Scope,
    /// Why it may stand there.
    pub reason: &'static str,
}

/// This file, where findings about [`POLICY_ALLOW`] itself are reported.
const POLICY_SOURCE: &str = "xtask/src/hygiene/policy.rs";

/// The text of the comment line that opens a marked region (built here so that this line is
/// not a marker itself).
pub(crate) const REGION_START: &str = concat!("policy-override", ": allowed from here");
/// The text of the comment line that closes a marked region.
pub(crate) const REGION_END: &str = concat!("policy-override", ": allowed up to here");

// policy-override: allowed from here (the allow-list names the lines it allows)
/// The only places that may spell an override (see the module documentation).
pub(crate) const POLICY_ALLOW: &[Allowed] = &[
    Allowed {
        path: POLICY_SOURCE,
        scope: Scope::Marked,
        reason: "the rule itself: the patterns it looks for, this list, and the fixtures of its \
                 unit tests, each in a marked region",
    },
    Allowed {
        path: "crates/console-shell/src/inject.rs",
        scope: Scope::Lines(&[
            r#"&["-EncodedCommand", "RwBlAHQALQBEAGEAdABlAA=="]"#,
            r#"&["-NoLogo", "-ExecutionPolicy"]"#,
            r#"&["-ExecutionPolicy", "Restricted"]"#,
            r#"&["-ex", "Bypass", "-NoLogo"]"#,
            r#"&["-ep", "RemoteSigned"]"#,
        ]),
        reason: "unit-test data: launch arguments a user may have configured, given to the \
                 classifier, which must keep them and add none (ADR-008 Amendment B)",
    },
    Allowed {
        path: "crates/console-shell/tests/live/powershell.rs",
        scope: Scope::Lines(&[r#"args: &["-ExecutionPolicy", "Restricted"]"#]),
        reason: "measures injection under the strictest policy (spec §5.4: it must work under \
                 the default policy without changing it); a stricter policy loosens nothing \
                 (COMMON.md)",
    },
];
// policy-override: allowed up to here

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

// policy-override: allowed from here (the patterns)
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
/// The named parameter that carries a value to `Set-Item` and `New-Item`, lower case. Any
/// prefix of it from two letters on counts (`-v` alone is ambiguous with `-Verbose`).
const VALUE_PARAMETER: &str = "value";
/// The WMI class whose method starts a process, lower case.
const WMI_PROCESS_CLASS: &str = "win32_process";
/// That method, lower case.
const WMI_CREATE_METHOD: &str = "create";
/// That method as a method call spells it (`$p.Create(…)`), letter case kept: Rust's
/// `OpenOptions::create` is another method.
const WMI_CREATE_CALL: &str = "Create";
/// The PowerShell parameters that name the method to run, lower case.
const WMI_METHOD_PARAMETERS: &[&str] = &["-methodname", "-name"];
/// The WMI command-line tool, lower case.
const WMI_TOOL: &str = "wmic";
/// The word before the method in the tool's command line (`wmic process call create`).
const WMI_TOOL_VERB: &str = "call";
// policy-override: allowed up to here

/// How many lines before or after the class name (or `wmic`) a call of the method makes them
/// one call: a class object is often taken on one line and its method called a few lines
/// later, and a Rust argument list puts the tool and its arguments on separate lines.
const WMI_LINE_WINDOW: usize = 8;

/// What a finding is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A switch or cmdlet that sets an execution policy.
    Policy,
    /// The process-scope policy variable set to a policy.
    Environment,
    /// A command line that carries its script encoded.
    Encoded,
    /// A process started through WMI (spec §6.8, §12.3).
    WmiProcess,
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
            Kind::WmiProcess => format!(
                "WMI process creation `{}`: Console never starts a process through WMI (spec \
                 §6.8, §12.3)",
                self.text
            ),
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
    // PowerShell also takes the alias after `--` and `/`. Spelled so, it is too common in
    // other tools' options and in paths, so it counts when a policy name follows.
    if name == POLICY_ALIAS {
        let (start, end) = policy_name_after(lower, name_end, same_line_separator)?;
        let text = format!("{} {}", written(), &text[start..end]);
        return Some(Hit { offset: at, kind: Kind::Policy, text });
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
    // `${env:Name}`: the brace closes the name.
    let after = end + usize::from(source_lower.as_bytes().get(end) == Some(&b'}'));
    let value = policy_name_after(&source_lower, after, assignment_separator)
        .or_else(|| value_parameter_after(&source_lower, after))
        .or_else(|| {
            // `Set-Item -Value Bypass -Path Env:Name`: on the PowerShell `Env:` drive, a
            // `-Value` with a policy name anywhere on the line sets the variable.
            lower[..at].ends_with("env:").then(|| value_parameter_on_line(&source_lower, at))?
        });
    let (start, value_end) = value?;
    let text = format!("{} {}", &scanned[at..end], &source[start..value_end]);
    Some(Hit { offset: at, kind: Kind::Environment, text })
}

/// The policy name passed as `-Value <name>` right after `from` (only separators between).
fn value_parameter_after(lower: &str, from: usize) -> Option<(usize, usize)> {
    let bytes = lower.as_bytes();
    let dash = from + bytes[from..].iter().take_while(|&&byte| assignment_separator(byte)).count();
    value_parameter_at(lower, dash)
}

/// The policy name passed as `-Value <name>` at `dash`, if a value parameter starts there.
fn value_parameter_at(lower: &str, dash: usize) -> Option<(usize, usize)> {
    let bytes = lower.as_bytes();
    if bytes.get(dash) != Some(&b'-') || !starts_word(bytes, dash) {
        return None;
    }
    let end = word_end(bytes, dash + 1);
    let name = &lower[dash + 1..end];
    (name.len() >= 2 && VALUE_PARAMETER.starts_with(name))
        .then(|| policy_name_after(lower, end, same_line_separator))?
}

/// The policy name passed as `-Value <name>` anywhere on the line that holds `at`.
fn value_parameter_on_line(lower: &str, at: usize) -> Option<(usize, usize)> {
    let line_start = lower[..at].rfind('\n').map_or(0, |newline| newline + 1);
    let line_end = lower[at..].find('\n').map_or(lower.len(), |newline| at + newline);
    (line_start..line_end).find_map(|dash| value_parameter_at(lower, dash))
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

/// What may stand between a parameter or verb and the value it introduces: blanks, line
/// breaks, quotes, and the separators `:`, `=`, and `,` (one argument per line in Rust).
fn wmi_separator(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\'' | b':' | b'=' | b',')
}

/// The word that ends right before `at` once separators are skipped, `-` counting as part of
/// a word (`-MethodName`).
fn word_before(lower: &str, at: usize) -> &str {
    let bytes = lower.as_bytes();
    let end = at - bytes[..at].iter().rev().take_while(|&&byte| wmi_separator(byte)).count();
    let start = end
        - bytes[..end]
            .iter()
            .rev()
            .take_while(|&&byte| lex::is_ident_byte(byte) || byte == b'-')
            .count();
    &lower[start..end]
}

/// Finds every WMI process creation in `scanned`, a view of `source` with the same byte
/// offsets (see the module documentation for the patterns). One hit per class name or `wmic`
/// that has a call of the method near it.
fn find_wmi_process_creation(scanned: &str, source: &str) -> Vec<Hit> {
    // ASCII lower case keeps every byte offset.
    let lower = scanned.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let method_len = WMI_CREATE_METHOD.len();
    let classes: Vec<usize> = lex::find_words(&lower, WMI_PROCESS_CLASS).collect();
    let tools: Vec<usize> = lex::find_words(&lower, WMI_TOOL).collect();
    if classes.is_empty() && tools.is_empty() {
        return Vec::new();
    }
    // The method name where something calls it: (offset, line, after the tool's verb).
    let calls: Vec<(usize, usize, bool)> = lex::find_words(&lower, WMI_CREATE_METHOD)
        .filter_map(|at| {
            let before = at.checked_sub(1).map(|index| bytes[index]);
            let after = bytes.get(at + method_len).copied();
            // `$p.Create(…)`, `p.Create "…"`.
            let method_call =
                before == Some(b'.') && &scanned[at..at + method_len] == WMI_CREATE_CALL;
            // `"Create"`, `'Create'`: the method's name as a string.
            let quoted = matches!(before, Some(b'"' | b'\'')) && after == before;
            let word = word_before(&lower, at);
            // `-MethodName Create`, `-Name 'Create'`.
            let parameter = WMI_METHOD_PARAMETERS.contains(&word);
            let verb = word == WMI_TOOL_VERB;
            (method_call || quoted || parameter || verb)
                .then(|| (at, lex::line_of(source, at), verb))
        })
        .collect();
    let near = |at: usize, tool: bool| {
        let line = lex::line_of(source, at);
        calls.iter().find(|&&(call, call_line, verb)| {
            call_line.abs_diff(line) <= WMI_LINE_WINDOW && (!tool || (verb && call > at))
        })
    };
    // The words are ASCII, so these are the bytes of the text as written.
    let written = |at: usize, len: usize| &scanned[at..at + len];
    let mut hits = Vec::new();
    for (words, word_len, tool) in
        [(classes, WMI_PROCESS_CLASS.len(), false), (tools, WMI_TOOL.len(), true)]
    {
        for at in words {
            if let Some(&(call, _, _)) = near(at, tool) {
                let text = format!("{} … {}", written(at, word_len), written(call, method_len));
                hits.push(Hit { offset: at, kind: Kind::WmiProcess, text });
            }
        }
    }
    hits
}

/// `src` with every comment replaced by spaces (line breaks kept): the code and the literals
/// of a Rust file, at the same byte offsets.
fn without_comments(src: &str) -> String {
    let comments = Lexed::new(src).comments();
    let mut out = String::with_capacity(src.len());
    for (at, ch) in src.char_indices() {
        // In the comment view, a byte that is neither a blank nor a line break is a comment's.
        if ch != '\n' && comments.as_bytes()[at] != b' ' {
            out.extend(std::iter::repeat_n(' ', ch.len_utf8()));
        } else {
            out.push(ch);
        }
    }
    out
}

/// Applies rule 9 to one tracked file that is [`in_scope`].
pub(crate) fn check(path: &str, src: &str) -> Vec<Violation> {
    check_with(POLICY_ALLOW, path, src)
}

fn check_with(table: &[Allowed], path: &str, src: &str) -> Vec<Violation> {
    let error =
        |line: usize, detail: String| Violation::error(Rule::PolicyOverride, path, line, detail);
    let is_rust = text::extension(path).is_some_and(|ext| ext.eq_ignore_ascii_case("rs"));
    let mut hits = if is_rust {
        find_in(&Lexed::new(src).literals_joined(), src)
    } else {
        find_overrides(src)
    };
    hits.extend(if is_rust {
        find_wmi_process_creation(&without_comments(src), src)
    } else {
        find_wmi_process_creation(src, src)
    });
    let mut found = Vec::new();
    // Where overrides may stand, each with a description for a stale entry: (first line, last
    // line, what).
    let mut allowed: Vec<(usize, usize, String)> = Vec::new();
    match table.iter().find(|entry| entry.path == path).map(|entry| entry.scope) {
        None => {}
        Some(Scope::Lines(patterns)) => {
            for pattern in patterns {
                let lines: Vec<usize> = src
                    .lines()
                    .enumerate()
                    .filter(|(_, text)| text.contains(pattern))
                    .map(|(index, _)| index + 1)
                    .collect();
                if lines.is_empty() {
                    let detail = format!(
                        "the POLICY_ALLOW line `{pattern}` is not in this file: remove the entry"
                    );
                    found.push(error(1, detail));
                }
                for line in lines {
                    allowed.push((line, line, format!("the POLICY_ALLOW line `{pattern}`")));
                }
            }
        }
        Some(Scope::Marked) => {
            let Regions { regions, broken } = marked_regions(src);
            if regions.is_empty() && broken.is_empty() {
                found.push(error(
                    1,
                    "POLICY_ALLOW marks regions in this file, and it has none: \
                                     mark them or remove the entry"
                        .to_owned(),
                ));
            }
            found.extend(broken.into_iter().map(|(line, detail)| error(line, detail)));
            for (first, last) in regions {
                allowed.push((first, last, format!("the marked region from line {first}")));
            }
        }
    }
    let mut used = vec![false; allowed.len()];
    for hit in &hits {
        let line = lex::line_of(src, hit.offset);
        match allowed.iter().position(|(first, last, _)| (*first..=*last).contains(&line)) {
            Some(index) => used[index] = true,
            None => found.push(error(line, hit.detail())),
        }
    }
    for ((first, _, what), used) in allowed.into_iter().zip(used) {
        if !used {
            found.push(error(first, format!("{what} holds no override: remove the entry")));
        }
    }
    found
}

/// The marked regions of a file, and its markers that do not pair up.
struct Regions {
    /// `(first line, last line)` of each region, markers included.
    regions: Vec<(usize, usize)>,
    /// `(line, detail)` of each marker that does not pair up.
    broken: Vec<(usize, String)>,
}

/// The marked regions of `src` (see [`Scope::Marked`]).
fn marked_regions(src: &str) -> Regions {
    let mut regions = Vec::new();
    let mut broken = Vec::new();
    let mut open: Option<usize> = None;
    for (index, text) in src.lines().enumerate() {
        let line = index + 1;
        if text.contains(REGION_START) {
            if let Some(first) = open {
                broken.push((
                    line,
                    format!("a marked region starts inside the one from line {first}"),
                ));
            }
            open = Some(line);
        } else if text.contains(REGION_END) {
            match open.take() {
                Some(first) => regions.push((first, line)),
                None => broken.push((line, "a marked region ends that never started".to_owned())),
            }
        }
    }
    if let Some(first) = open {
        broken.push((first, "a marked region starts here and never ends".to_owned()));
    }
    Regions { regions, broken }
}

/// Rule 9 over the tracked list: every entry of [`POLICY_ALLOW`] names a tracked file that is in
/// the working tree and that this rule reads, so that no entry outlives a deleted or renamed
/// file. Reported at [`POLICY_SOURCE`].
pub(crate) fn check_allow_list(root: &Path, tracked: &[&str]) -> Vec<Violation> {
    check_allow_list_with(POLICY_ALLOW, root, tracked)
}

fn check_allow_list_with(table: &[Allowed], root: &Path, tracked: &[&str]) -> Vec<Violation> {
    let mut found = Vec::new();
    for entry in table {
        let full = root.join(entry.path);
        let mut head = [0u8; 2];
        let head_len = fs::File::open(&full).and_then(|mut file| file.read(&mut head)).unwrap_or(0);
        let problem = if !tracked.contains(&entry.path) {
            Some("is not tracked")
        } else if !full.is_file() {
            Some("is not in the working tree")
        } else if !in_scope(entry.path, &head[..head_len]) {
            Some("is not a file this rule reads")
        } else {
            None
        };
        if let Some(problem) = problem {
            let detail = format!(
                "POLICY_ALLOW names `{}`, which {problem}: remove or update the entry",
                entry.path
            );
            found.push(Violation::error(Rule::PolicyOverride, POLICY_SOURCE, 1, detail));
        }
    }
    found
}

// policy-override: allowed from here (the unit tests spell every pattern)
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
        // The alias after `--` or `/` counts with a policy name behind it (WP M1-25 review).
        assert_eq!(found("powershell /ep Bypass -File x.ps1"), ["/ep Bypass"]);
        assert_eq!(found("pwsh --ep Bypass"), ["--ep Bypass"]);
        assert_eq!(found("pwsh /EP:RemoteSigned"), ["/EP RemoteSigned"]);
        assert_eq!(found(r#"["--ep", "Unrestricted"]"#), ["--ep Unrestricted"]);
        // The short names are too short to tell from a path or another tool's long option.
        for text in [
            "tool --ep 3",
            "tool --ep default",
            "cd /ep bypassed",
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
            // WP M1-25 review: the braced variable and the named parameters of the `Env:` drive.
            ("${env:PSExecutionPolicyPreference} = 'Bypass'", "PSExecutionPolicyPreference Bypass"),
            (
                "Set-Item -Path Env:PSExecutionPolicyPreference -Value Bypass",
                "PSExecutionPolicyPreference Bypass",
            ),
            (
                "Set-Item -Path Env:\\PSExecutionPolicyPreference -Value:'RemoteSigned'",
                "PSExecutionPolicyPreference RemoteSigned",
            ),
            (
                "New-Item -Path Env:PSExecutionPolicyPreference -Va Unrestricted -Force",
                "PSExecutionPolicyPreference Unrestricted",
            ),
            (
                "Set-Item -Value Bypass -Path Env:PSExecutionPolicyPreference",
                "PSExecutionPolicyPreference Bypass",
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
            "${env:PSExecutionPolicyPreference} = $null",
            "Remove-Item -Path Env:PSExecutionPolicyPreference -Verbose",
            "Set-Item -Path Env:PSExecutionPolicyPreference -Value $null",
            "Set-Item -Path Env:PSExecutionPolicyPreference -V Bypass",
            "Get-Item -Path Env:PSExecutionPolicyPreference -ErrorAction Ignore",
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
            "tools/probe.py",
            "tools/start.js",
            "tools/start.vbs",
            "tools/start.wsf",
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

    /// The lines `body` framed by the markers of a region.
    fn marked(body: &str) -> String {
        format!("// {REGION_START} (fixture)\n{body}// {REGION_END}\n")
    }

    const TABLE: &[Allowed] = &[
        Allowed { path: "tools/rule.rs", scope: Scope::Marked, reason: "the rule" },
        Allowed {
            path: "scripts/strict.ps1",
            scope: Scope::Lines(&["-ExecutionPolicy Restricted", "pwsh -enc $data"]),
            reason: "stricter",
        },
        Allowed {
            path: "crates/x/src/strict.rs",
            scope: Scope::Lines(&["// keep: strict"]),
            reason: "stricter",
        },
    ];

    #[test]
    fn the_allow_list_matches_exact_paths_and_exact_lines() {
        let script = "pwsh -ExecutionPolicy Bypass -File a.ps1\n\
                      pwsh -ExecutionPolicy Restricted -File a.ps1\n\
                      pwsh -enc $data\n";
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
    fn a_stale_allow_list_line_is_reported() {
        // The line is gone.
        let script =
            "pwsh -ExecutionPolicy Restricted -File a.ps1\n# the encoded line was removed\n";
        assert_eq!(
            rendered(&check_with(TABLE, "scripts/strict.ps1", script)),
            ["scripts/strict.ps1:1: policy-override: the POLICY_ALLOW line `pwsh -enc $data` is \
                 not in this file: remove the entry"]
        );
        // The line is there and holds no override any more.
        assert_eq!(
            rendered(&check_with(TABLE, "crates/x/src/strict.rs", "fn f() {}\n// keep: strict\n")),
            ["crates/x/src/strict.rs:2: policy-override: the POLICY_ALLOW line `// keep: strict` \
                 holds no override: remove the entry"]
        );
    }

    /// WP M1-25 review: the rule's own source is allowed only in its marked regions.
    #[test]
    fn a_marked_file_is_allowed_only_inside_its_regions() {
        let inside = "const P: &str = \"-ExecutionPolicy\";\n";
        let src = format!("fn f() {{}}\n{}{}", marked(inside), marked(inside));
        assert_eq!(check_with(TABLE, "tools/rule.rs", &src), Vec::new());

        // An override outside the regions is an error like anywhere else.
        let src = format!("{}const Q: &str = \"-ep\";\n", marked(inside));
        assert_eq!(
            rendered(&check_with(TABLE, "tools/rule.rs", &src)),
            ["tools/rule.rs:4: policy-override: execution-policy override `-ep`"]
        );

        // A region without an override, and a file without regions, are stale.
        let src = format!("{}{}", marked(inside), marked("fn g() {}\n"));
        assert_eq!(
            rendered(&check_with(TABLE, "tools/rule.rs", &src)),
            ["tools/rule.rs:4: policy-override: the marked region from line 4 holds no \
                 override: remove the entry"]
        );
        assert_eq!(
            rendered(&check_with(TABLE, "tools/rule.rs", "fn f() {}\n")),
            ["tools/rule.rs:1: policy-override: POLICY_ALLOW marks regions in this file, and it \
                 has none: mark them or remove the entry"]
        );

        // Markers that do not pair up are errors, and allow nothing.
        let unterminated = format!("// {REGION_START}\n{inside}");
        assert_eq!(
            rendered(&check_with(TABLE, "tools/rule.rs", &unterminated)),
            [
                "tools/rule.rs:1: policy-override: a marked region starts here and never ends",
                "tools/rule.rs:2: policy-override: execution-policy override `-ExecutionPolicy`",
            ]
        );
        let stray_end = format!("{inside}// {REGION_END}\n");
        assert_eq!(
            rendered(&check_with(TABLE, "tools/rule.rs", &stray_end)),
            [
                "tools/rule.rs:1: policy-override: execution-policy override `-ExecutionPolicy`",
                "tools/rule.rs:2: policy-override: a marked region ends that never started",
            ]
        );
        let nested = format!("// {REGION_START}\n{}", marked(inside));
        assert!(
            rendered(&check_with(TABLE, "tools/rule.rs", &nested)).contains(
                &"tools/rule.rs:2: policy-override: a marked region starts inside the \
                            one from line 1"
                    .to_owned()
            )
        );
        // A marker only counts in its own file's entry: elsewhere it allows nothing.
        assert_eq!(check_with(TABLE, "crates/x/src/other.rs", &marked(inside)).len(), 1);
    }

    /// WP M1-25 review: an entry for a deleted, renamed, or unread file is an error.
    #[test]
    fn an_allow_list_entry_for_a_missing_file_is_reported() {
        let table: &[Allowed] = &[
            Allowed { path: "tools/rule.rs", scope: Scope::Marked, reason: "kept" },
            Allowed { path: "scripts/renamed.ps1", scope: Scope::Lines(&["x"]), reason: "gone" },
            Allowed { path: "scripts/deleted.ps1", scope: Scope::Lines(&["x"]), reason: "gone" },
            Allowed { path: "docs/notes.md", scope: Scope::Lines(&["x"]), reason: "unread" },
        ];
        let (dir, _) = fixture(&[
            ("tools/rule.rs", b"fn f() {}\n"),
            ("scripts/renamed2.ps1", b"x\n"),
            ("docs/notes.md", b"x\n"),
        ]);
        // `deleted.ps1` is still in the index but no longer in the working tree.
        let tracked = ["tools/rule.rs", "scripts/deleted.ps1", "docs/notes.md"];
        assert_eq!(
            rendered(&check_allow_list_with(table, dir.path(), &tracked)),
            [
                "xtask/src/hygiene/policy.rs:1: policy-override: POLICY_ALLOW names \
                 `docs/notes.md`, which is not a file this rule reads: remove or update the entry",
                "xtask/src/hygiene/policy.rs:1: policy-override: POLICY_ALLOW names \
                 `scripts/deleted.ps1`, which is not in the working tree: remove or update the entry",
                "xtask/src/hygiene/policy.rs:1: policy-override: POLICY_ALLOW names \
                 `scripts/renamed.ps1`, which is not tracked: remove or update the entry",
            ]
        );
        // The real list names files of this repository.
        let root = crate::hygiene::workspace_root();
        let tracked: Vec<&str> = POLICY_ALLOW.iter().map(|entry| entry.path).collect();
        assert_eq!(check_allow_list(&root, &tracked), Vec::new());
    }

    #[test]
    fn the_real_allow_list_is_exact_and_explained() {
        for entry in POLICY_ALLOW {
            assert!(!entry.reason.trim().is_empty(), "{} needs a reason", entry.path);
            assert!(!entry.path.ends_with('/') && !entry.path.contains('*'), "{}", entry.path);
            if let Scope::Lines(lines) = entry.scope {
                assert!(!lines.is_empty(), "{}", entry.path);
                assert!(lines.iter().all(|line| !line.trim().is_empty()), "{}", entry.path);
            }
        }
        // Only the rule's own source marks regions.
        let marked: Vec<&str> = POLICY_ALLOW
            .iter()
            .filter(|entry| entry.scope == Scope::Marked)
            .map(|entry| entry.path)
            .collect();
        assert_eq!(marked, [POLICY_SOURCE]);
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
        // An allowed file is allowed only on its lines, and the rule's own source only in its
        // regions.
        let other_line = "x(\"-ExecutionPolicy\", \"Bypass\")\n";
        for path in ["crates/console-shell/src/inject.rs", POLICY_SOURCE] {
            let found = check(path, other_line);
            assert!(
                found.iter().any(|v| v.detail == "execution-policy override `-ExecutionPolicy`"),
                "{path}: {found:?}"
            );
        }
    }

    /// Rule 9 over a tree: source and script files are read, documents and the machine owner's
    /// configuration are not, and only the marked regions of the rule's own source are silent.
    #[test]
    fn policy_overrides_are_found_in_code_and_scripts_only() {
        let launch = b"pwsh -NoProfile -ExecutionPolicy Bypass -File x.ps1\n";
        let own = marked("const P: &str = \"-ExecutionPolicy\";\n");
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
            // The rule's own source spells what it looks for, in a region; its neighbours do not.
            (POLICY_SOURCE, own.as_bytes()),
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

    /// The WMI process creations found in a script text, as written.
    fn wmi(text: &str) -> Vec<String> {
        find_wmi_process_creation(text, text).into_iter().map(|hit| hit.text).collect()
    }

    /// The detail of a WMI finding.
    const WMI_DETAIL: &str = "Console never starts a process through WMI (spec §6.8, §12.3)";

    /// Spec §6.8, §12.3: the usual spellings of starting a process through WMI are found.
    #[test]
    fn wmi_process_creation_is_found() {
        for (text, expected) in [
            (
                "Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{ \
                 CommandLine = 'calc.exe' }",
                "Win32_Process … Create",
            ),
            (
                "Invoke-WmiMethod -Class win32_process -Name create -ArgumentList notepad.exe",
                "win32_process … create",
            ),
            ("([wmiclass]'Win32_Process').Create('cmd.exe /c x')", "Win32_Process … Create"),
            (
                "$p = [WMIClass]\"\\\\.\\root\\cimv2:Win32_Process\"\n$n = 1\n$p.Create($line)",
                "Win32_Process … Create",
            ),
            (
                "Set p = GetObject(\"winmgmts:root\\cimv2:Win32_Process\")\n\
                 r = p.Create(\"notepad.exe\", Null, Null, id)",
                "Win32_Process … Create",
            ),
            ("c.Win32_Process.Create(CommandLine=\"x\")", "Win32_Process … Create"),
            (
                "Invoke-CimMethod -ClassName Win32_Process -MethodName:'Create' -Arguments $a",
                "Win32_Process … Create",
            ),
            ("wmic process call create \"cmd.exe /c x\"", "wmic … create"),
            ("WMIC /node:host PROCESS CALL CREATE x", "WMIC … CREATE"),
        ] {
            assert_eq!(wmi(text), [expected], "{text}");
        }
        // The tool with the class: both name the call.
        assert_eq!(
            wmi("wmic path win32_process call create \"cmd.exe\""),
            ["win32_process … create", "wmic … create"]
        );
        // The method may come first, and up to eight lines away; nine lines is too far.
        assert_eq!(
            wmi("$m = 'Create'\nInvoke-CimMethod -ClassName Win32_Process -MethodName $m").len(),
            1
        );
        assert_eq!(wmi(&format!("Win32_Process{}$p.Create(1)", "\n".repeat(8))).len(), 1);
        let far = format!("Win32_Process{}$p.Create(1)", "\n".repeat(9));
        assert_eq!(wmi(&far), Vec::<String>::new());
        let far = format!("wmic process{}call create x", "\n".repeat(9));
        assert_eq!(wmi(&far), Vec::<String>::new());
    }

    /// Reading process information through WMI, and words that only contain the patterns, are
    /// not findings.
    #[test]
    fn wmi_queries_and_lookalike_words_are_not_findings() {
        for text in [
            "Get-CimInstance Win32_Process -Filter \"ProcessId = $PID\" | ForEach-Object { $_.CommandLine }",
            "Get-CimInstance Win32_Processor | Measure-Object LoadPercentage\n# create a report",
            "$s = ([wmiclass]'Win32_ProcessStartup').CreateInstance()",
            "CreateProcessW(app, line); Win32_Process_Created",
            "let f = File::create_new(path); // Win32_Process",
            "wmic cpu get name",
            "wmic process list brief\n# create a report",
            "wmic process list brief\n$report.Create()",
            "mywmic call create",
            // The word `create` near a query, where nothing asks WMI to run it.
            "Get-CimInstance Win32_Process | Select-Object CommandLine\nlet f = File::create(&p)?;",
            "Get-CimInstance Win32_Process\nlet o = OpenOptions::new().create(true).open(p);",
            "Get-CimInstance Win32_Process\n# create a report from the list",
            "Get-CimInstance Win32_Process\n$f = [IO.File]::Create($path)",
            "Get-CimInstance Win32_Process\nNew-Item -Name report.txt # then create it",
        ] {
            assert_eq!(wmi(text), Vec::<String>::new(), "{text}");
        }
    }

    /// In Rust, code and literals are read for WMI process creation; comments are not.
    #[test]
    fn rust_is_read_in_code_and_literals_for_wmi() {
        let comments = "/// Never WMI `Win32_Process.Create` (spec §6.8).\n\
                        // Win32_Process.Create\nfn f() {}\n";
        assert_eq!(in_rust(comments), Vec::<String>::new());
        let literals = "fn f() {\n    let class = BSTR::from(\"Win32_Process\");\n    \
                        let method = BSTR::from(\"Create\");\n}\n";
        assert_eq!(
            in_rust(literals),
            [format!(
                "crates/x/src/a.rs:2: policy-override: WMI process creation `Win32_Process … \
                 Create`: {WMI_DETAIL}"
            )]
        );
        let code =
            "fn f(w: &Wmi) {\n    w.exec_class_method::<Win32_Process, _>(\"Create\", p);\n}\n";
        assert_eq!(in_rust(code).len(), 1);
        // The tool on one line, its arguments on the next.
        let tool = "fn f() {\n    Command::new(\"wmic\")\n        \
                    .args([\"process\", \"call\", \"create\", \"notepad.exe\"])\n        \
                    .spawn();\n}\n";
        assert_eq!(
            in_rust(tool),
            [format!(
                "crates/x/src/a.rs:2: policy-override: WMI process creation `wmic … create`: \
                 {WMI_DETAIL}"
            )]
        );
        // A query next to Rust's own `create` methods is not a call of the WMI method.
        let query = "fn f() {\n    let q = \"Get-CimInstance Win32_Process\";\n    \
                     let f = File::create(&path)?;\n    \
                     let o = OpenOptions::new().create(true);\n}\n";
        assert_eq!(in_rust(query), Vec::<String>::new());
    }

    /// WMI process creation is found in scripts of every kind, and may stand only where an
    /// override may: the test data of the rule's own source, in its marked regions.
    #[test]
    fn wmi_process_creation_is_found_in_scripts_and_allowed_only_in_marked_regions() {
        let launch = b"Set p = GetObject(\"winmgmts:Win32_Process\")\np.Create \"calc.exe\"\n";
        let own = marked("const C: &str = \"Win32_Process\";\nconst M: &str = \"Create\";\n");
        let (dir, files) = fixture(&[
            (".gitattributes", GITATTRIBUTES.as_bytes()),
            ("tools/start.vbs", launch),
            ("tools/start.ps1", b"# setup\nInvoke-WmiMethod -Class Win32_Process -Name Create\n"),
            ("tools/run", b"#!/bin/sh\nwmic.exe process call create notepad.exe\n"),
            ("crates/x/src/lib.rs", b"//! Never `Win32_Process.Create`.\nfn f() {}\n"),
            ("docs/notes.md", launch),
            (POLICY_SOURCE, own.as_bytes()),
        ]);
        assert_eq!(
            rendered(&check_tree(dir.path(), &files)),
            [
                format!(
                    "tools/run:2: policy-override: WMI process creation `wmic … create`: \
                     {WMI_DETAIL}"
                ),
                format!(
                    "tools/start.ps1:2: policy-override: WMI process creation `Win32_Process … \
                     Create`: {WMI_DETAIL}"
                ),
                format!(
                    "tools/start.vbs:1: policy-override: WMI process creation `Win32_Process … \
                     Create`: {WMI_DETAIL}"
                ),
            ]
        );
        // Outside its regions the rule's own source is under the rule like any other file.
        let outside = "const C: &str = \"Win32_Process\";\nconst M: &str = \"Create\";\n";
        let found = check(POLICY_SOURCE, outside);
        assert!(
            found.iter().any(|v| v.line == 1 && v.detail.starts_with("WMI process creation")),
            "{found:?}"
        );
    }
}
// policy-override: allowed up to here

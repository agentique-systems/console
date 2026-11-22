//! Rule 6: OS-specific code is contained (spec §11.1 rule 4, §12, ADR-016).
//!
//! What is detected:
//!
//! - in `.rs` files: `#[cfg(…)]`, `#![cfg(…)]`, `cfg!(…)`, `#[cfg_attr(…, …)]`, and
//!   `cfg_select!` whose predicate names an operating system or platform family
//!   ([`OS_PREDICATES`]), found by a lexer that skips comments and literals;
//! - in `Cargo.toml` manifests: every `target.<selector>` table, found by parsing the TOML.
//!
//! What is NOT detected, and stays a review matter:
//!
//! - a `cfg` whose predicate is built by a macro, for example `#[cfg($target)]` inside
//!   `macro_rules!`: the scanner sees the macro variable, not the value it will have;
//! - run-time checks such as `std::env::consts::OS == "windows"` or `consts::FAMILY`: they
//!   are ordinary expressions, not conditional compilation;
//! - `cfg` values set by a build script (`cargo:rustc-cfg=…`).

use super::lex::{self, Lexed};
use super::{Rule, Violation};

/// How much OS-specific configuration a path may contain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scope {
    /// Adapter crates and tooling: `cfg` in Rust code and `[target.…]` manifest tables.
    Full,
    /// GPUI crates: manifest tables, and Rust `cfg` for GPUI glue only. Hygiene cannot tell
    /// glue from logic, so Rust uses are listed as warnings for the reviewer.
    GuiGlue,
}

/// The only places where OS-specific `cfg` may appear (spec §11.1 rule 4: "OS-specific code
/// lives only in the adapter crates and in GPUI"). Paths are repository-relative directory
/// prefixes. `xtask` and `benchmarks` are tooling, not product code. Everything else needs an
/// ADR and a new entry here.
pub(crate) const OS_CFG_ALLOW: &[(&str, Scope)] = &[
    ("crates/console-platform/", Scope::Full),
    ("crates/console-pty/", Scope::Full),
    // The WSL2 crate (protocol A-1, the agent install, path translation, ADR-116) is
    // platform-neutral; only these files may name an OS: the host's path style in `uri`, a test
    // of `path`, and the system tests' POSIX shell sandbox (Git for Windows' `sh.exe`,
    // Linux-only cases).
    ("crates/console-wsl/src/uri.rs", Scope::Full),
    ("crates/console-wsl/src/path.rs", Scope::Full),
    ("crates/console-wsl/tests/system.rs", Scope::Full),
    ("apps/console-wsl-agent/", Scope::Full),
    ("xtask/", Scope::Full),
    ("benchmarks/", Scope::Full),
    ("crates/console-ui/", Scope::GuiGlue),
    ("apps/console/", Scope::GuiGlue),
    // Test code only (the product code of this package stays under the rule): the daemon
    // integration harness needs job objects on Windows and signals on unix.
    ("integration-tests/", Scope::Full),
];

/// Configuration predicates that select an operating system or platform family.
pub(crate) const OS_PREDICATES: &[&str] =
    &["windows", "unix", "target_os", "target_family", "target_vendor", "target_env"];

/// One OS-specific `cfg` use in a Rust source file.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CfgUse {
    /// 1-based line of the `cfg` token.
    pub line: usize,
    /// The use as written, with whitespace collapsed.
    pub text: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Form {
    /// `#[cfg(…)]`, `#![cfg(…)]`, `cfg!(…)`.
    Cfg,
    /// `#[cfg_attr(predicate, …)]`: only the predicate matters.
    CfgAttr,
    /// `cfg_select! { predicate => … }`.
    CfgSelect,
}

/// Finds every OS-specific `cfg`, `cfg!`, `cfg_attr`, and `cfg_select!` in Rust source.
/// Comments and string literals are ignored.
pub(crate) fn find_os_cfg(src: &str) -> Vec<CfgUse> {
    let code = Lexed::new(src).code();
    let bytes = code.as_bytes();
    let mut uses = Vec::new();
    for (word, form) in
        [("cfg", Form::Cfg), ("cfg_attr", Form::CfgAttr), ("cfg_select", Form::CfgSelect)]
    {
        for at in lex::find_words(&code, word) {
            let mut i = lex::skip_ws(bytes, at + word.len());
            let is_macro = bytes.get(i) == Some(&b'!');
            if is_macro {
                i = lex::skip_ws(bytes, i + 1);
            }
            let plausible = match form {
                Form::Cfg => is_macro || !is_call_or_definition(bytes, at),
                Form::CfgAttr => !is_macro && !is_call_or_definition(bytes, at),
                Form::CfgSelect => is_macro,
            };
            let opens = match bytes.get(i) {
                Some(b'(') => true,
                Some(b'{' | b'[') => is_macro,
                _ => false,
            };
            if !plausible || !opens {
                continue;
            }
            let Some(close) = lex::matching_close(bytes, i) else { continue };
            let inner = &code[i + 1..close];
            let predicate = if form == Form::CfgAttr { first_argument(inner) } else { inner };
            if OS_PREDICATES.iter().any(|p| lex::find_words(predicate, p).next().is_some()) {
                uses.push(CfgUse { line: lex::line_of(src, at), text: squash(&src[at..=close]) });
            }
        }
    }
    uses.sort_by_key(|u| u.line);
    uses
}

/// True when the identifier at `at` is a method call (`x.cfg(…)`), a path segment
/// (`build::cfg(…)`), or a function definition (`fn cfg(…)`), not an attribute.
fn is_call_or_definition(bytes: &[u8], at: usize) -> bool {
    let before = &bytes[..at];
    let trimmed =
        before.len() - before.iter().rev().take_while(|c| c.is_ascii_whitespace()).count();
    let before = &before[..trimmed];
    match before.last() {
        Some(b'.' | b':') => true,
        _ => {
            before.ends_with(b"fn")
                && !before[..before.len() - 2].last().copied().is_some_and(lex::is_ident_byte)
        }
    }
}

/// The text before the first comma that is not nested in brackets.
fn first_argument(inner: &str) -> &str {
    let mut depth = 0usize;
    for (i, c) in inner.bytes().enumerate() {
        match c {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => return &inner[..i],
            _ => {}
        }
    }
    inner
}

/// Collapses whitespace and shortens long snippets for one-line reports.
fn squash(text: &str) -> String {
    const MAX_CHARS: usize = 100;
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.chars().count() <= MAX_CHARS {
        joined
    } else {
        let mut short: String = joined.chars().take(MAX_CHARS).collect();
        short.push('…');
        short
    }
}

/// Finds the platform-specific tables of a Cargo manifest: everything below the top-level
/// `target` key, whether the selector is a `cfg(…)` expression or a target triple.
///
/// The manifest is parsed as TOML, so every spelling is found: `[target.'cfg(unix)'.x]`,
/// `[target . 'cfg(unix)' . x]`, `["target".'cfg(unix)'.x]`, dotted keys, and an inline
/// `target = { … }`. Returns `(line, table)` pairs with the table in canonical form; the line
/// is a best-effort hint found by text search. `Err` carries the TOML error.
pub(crate) fn find_target_tables(manifest: &str) -> Result<Vec<(usize, String)>, String> {
    let parsed: toml::Table =
        manifest.parse().map_err(|error: toml::de::Error| error.message().to_string())?;
    let Some(target) = parsed.get("target") else { return Ok(Vec::new()) };
    let Some(selectors) = target.as_table() else {
        return Ok(vec![(locate(manifest, &["target"]), "[target]".to_string())]);
    };
    let mut found = Vec::new();
    for (selector, sections) in selectors {
        match sections.as_table().filter(|sections| !sections.is_empty()) {
            Some(sections) => {
                for section in sections.keys() {
                    let line = locate(manifest, &["target", selector, section]);
                    found.push((line, format!("[target.'{selector}'.{section}]")));
                }
            }
            None => {
                let line = locate(manifest, &["target", selector]);
                found.push((line, format!("[target.'{selector}']")));
            }
        }
    }
    found.sort();
    Ok(found)
}

/// The 1-based line that most likely declares a table: the first line (comments removed)
/// that contains all of `words`, then all but the last, and so on; line 1 when nothing
/// matches (for example when the selector is written with escapes).
fn locate(manifest: &str, words: &[&str]) -> usize {
    let lines: Vec<&str> = manifest.lines().map(strip_toml_comment).collect();
    (1..=words.len())
        .rev()
        .find_map(|count| {
            lines.iter().position(|line| words[..count].iter().all(|word| line.contains(word)))
        })
        .map_or(1, |index| index + 1)
}

/// Removes a trailing `# comment`, honouring quoted strings.
fn strip_toml_comment(line: &str) -> &str {
    let mut quote = None;
    for (i, c) in line.char_indices() {
        match (quote, c) {
            (None, '#') => return &line[..i],
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), _) if q == c => quote = None,
            _ => {}
        }
    }
    line
}

/// The scope that [`OS_CFG_ALLOW`] grants to a repository-relative path, if any.
pub(crate) fn scope_of(path: &str) -> Option<Scope> {
    OS_CFG_ALLOW.iter().find(|(prefix, _)| path.starts_with(prefix)).map(|&(_, scope)| scope)
}

/// Applies rule 6 to one tracked file. Only `.rs` files and `Cargo.toml` manifests are checked.
pub(crate) fn check(path: &str, src: &str) -> Vec<Violation> {
    let scope = scope_of(path);
    let name = path.rsplit('/').next().unwrap_or(path);
    if name == "Cargo.toml" {
        if scope.is_some() {
            return Vec::new();
        }
        return match find_target_tables(src) {
            Ok(tables) => tables
                .into_iter()
                .map(|(line, table)| {
                    let detail = format!(
                        "platform-specific manifest table {table} outside the adapter crates"
                    );
                    Violation::error(Rule::OsCfg, path, line, detail)
                })
                .collect(),
            // Never a silent pass: a manifest that cannot be parsed cannot be checked.
            Err(error) => {
                let detail =
                    format!("manifest is not valid TOML, so it cannot be checked: {error}");
                vec![Violation::error(Rule::OsCfg, path, 1, detail)]
            }
        };
    }
    if !path.ends_with(".rs") || scope == Some(Scope::Full) {
        return Vec::new();
    }
    find_os_cfg(src)
        .into_iter()
        .map(|found| match scope {
            Some(_) => {
                let detail = format!("{} (allowed for GPUI glue only, ADR-016)", found.text);
                Violation::warning(Rule::OsCfg, path, found.line, detail)
            }
            None => {
                let detail = format!("{} outside the adapter crates", found.text);
                Violation::error(Rule::OsCfg, path, found.line, detail)
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hygiene::Severity;

    fn texts(src: &str) -> Vec<String> {
        find_os_cfg(src).into_iter().map(|u| u.text).collect()
    }

    #[test]
    fn finds_the_attribute_macro_and_cfg_attr_forms() {
        let src = r#"
#[cfg(all(unix, feature = "x"))]
fn a() {}
fn b() -> bool { cfg!(target_os = "macos") }
#[cfg_attr(windows, path = "win.rs")]
mod c;
#![cfg(windows)]
#[cfg(not(target_family = "wasm"))]
fn d() {}
#[cfg(any(target_vendor = "apple", target_env = "msvc"))]
fn e() {}
"#;
        assert_eq!(
            find_os_cfg(src),
            [
                CfgUse { line: 2, text: r#"cfg(all(unix, feature = "x"))"#.into() },
                CfgUse { line: 4, text: r#"cfg!(target_os = "macos")"#.into() },
                CfgUse { line: 5, text: r#"cfg_attr(windows, path = "win.rs")"#.into() },
                CfgUse { line: 7, text: "cfg(windows)".into() },
                CfgUse { line: 8, text: r#"cfg(not(target_family = "wasm"))"#.into() },
                CfgUse {
                    line: 10,
                    text: r#"cfg(any(target_vendor = "apple", target_env = "msvc"))"#.into()
                },
            ]
        );
    }

    #[test]
    fn ignores_comments_and_string_literals() {
        let src = r##"
// #[cfg(windows)] in a line comment
/// Doc: use `cfg!(unix)` here.
/* block #[cfg(target_os = "linux")] /* nested cfg(unix) */ */
const A: &str = "#[cfg(windows)]";
const B: &str = r#"cfg!(target_os = "macos") and "quotes""#;
const C: &[u8] = b"cfg(unix)";
const Q: char = '"';
#[cfg(unix)]
fn real() {}
"##;
        assert_eq!(find_os_cfg(src), [CfgUse { line: 9, text: "cfg(unix)".into() }]);
    }

    #[test]
    fn spans_lines_and_tolerates_spacing() {
        let src = "#[cfg(\n    any(\n        windows,\n        test\n    )\n)]\nfn f() {}\n#[ cfg ( unix ) ]\nfn g() {}\n";
        assert_eq!(
            find_os_cfg(src),
            [
                CfgUse { line: 1, text: "cfg( any( windows, test ) )".into() },
                CfgUse { line: 8, text: "cfg ( unix )".into() },
            ]
        );
    }

    #[test]
    fn finds_nested_cfg_and_cfg_select() {
        let src = r#"
#[cfg_attr(feature = "x", cfg(windows))]
fn a() {}
fn b() { cfg_select! { unix => { one() } _ => { two() } } }
"#;
        assert_eq!(
            texts(src),
            ["cfg(windows)", "cfg_select! { unix => { one() } _ => { two() } }"]
        );
    }

    #[test]
    fn neutral_configuration_is_not_reported() {
        let src = r#"
#[cfg(test)]
mod tests {}
#[cfg(feature = "windows")]
fn a() {}
#[cfg_attr(test, allow(unused))]
fn b() {}
#[cfg_attr(feature = "serde", serde(rename = "unix"))]
struct S;
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
fn c() -> bool { cfg!(debug_assertions) }
fn cfg(windows: bool) -> bool { windows }
fn d(build: Build, unix: bool) { build.cfg(unix); other::cfg(unix); let windows = 1; }
"#;
        assert_eq!(texts(src), Vec::<String>::new());
    }

    #[test]
    fn manifest_tables_are_found_with_line_numbers() {
        let manifest = r#"[package]
name = "x" # [target.'cfg(windows)'.dependencies] in a comment
description = "[target.x] in a string"

[dependencies]
target-lexicon = "1"

[target.'cfg(windows)'.dependencies]
windows = "0.62"

[target."cfg(unix)".dev-dependencies] # trailing comment
rustix = "1"

[target.x86_64-pc-windows-msvc.dependencies]
"#;
        assert_eq!(
            find_target_tables(manifest),
            Ok(vec![
                (8, "[target.'cfg(windows)'.dependencies]".to_string()),
                (11, "[target.'cfg(unix)'.dev-dependencies]".to_string()),
                (14, "[target.'x86_64-pc-windows-msvc'.dependencies]".to_string()),
            ])
        );
    }

    #[test]
    fn every_toml_spelling_of_a_target_table_is_found() {
        // The three spellings the review found missing, plus dotted keys.
        for (manifest, line) in [
            (
                "[package]\nname = \"x\"\n\n[target . 'cfg(unix)' . dependencies]\nrustix = \"1\"\n",
                4,
            ),
            (
                "[package]\nname = \"x\"\n\n[\"target\".'cfg(unix)'.dependencies]\nrustix = \"1\"\n",
                4,
            ),
            (
                "target = { 'cfg(unix)' = { dependencies = { rustix = \"1\" } } }\n\n[package]\nname = \"x\"\n",
                1,
            ),
            ("target.'cfg(unix)'.dependencies.rustix = \"1\"\n\n[package]\nname = \"x\"\n", 1),
            // No single line names the whole table: the hint is the `[target]` header.
            ("[package]\nname = \"x\"\n\n[target]\n'cfg(unix)'.dependencies.rustix = \"1\"\n", 4),
        ] {
            assert_eq!(
                find_target_tables(manifest),
                Ok(vec![(line, "[target.'cfg(unix)'.dependencies]".to_string())]),
                "{manifest}"
            );
        }
    }

    #[test]
    fn manifests_without_target_tables_pass() {
        let manifest = "[package]\nname = \"target\"\n\n[dependencies]\ntarget-lexicon = \"1\"\n\n[package.metadata.x]\ntarget = \"y\"\n\n[profile.dev.package.target]\nopt-level = 1\n";
        assert_eq!(find_target_tables(manifest), Ok(Vec::new()));
    }

    #[test]
    fn a_selector_written_with_escapes_is_found_with_a_fallback_line() {
        let manifest = "[package]\nname = \"x\"\n\n[target.\"cfg(target_os = \\\"linux\\\")\".dependencies]\nrustix = \"1\"\n";
        assert_eq!(
            find_target_tables(manifest),
            Ok(vec![(4, "[target.'cfg(target_os = \"linux\")'.dependencies]".to_string())])
        );
    }

    #[test]
    fn an_unparsable_manifest_is_a_violation_not_a_pass() {
        let found = check("crates/console-store/Cargo.toml", "[package\nname = \"x\"\n");
        assert_eq!(found.len(), 1);
        assert!(found[0].to_string().starts_with(
            "crates/console-store/Cargo.toml:1: os-cfg: manifest is not valid TOML, so it cannot be checked: "
        ));
        // Allow-listed crates are not parsed at all.
        assert!(check("crates/console-pty/Cargo.toml", "[package\n").is_empty());
    }

    #[test]
    fn macro_built_and_run_time_checks_are_documented_gaps() {
        // Not detected by design (see the module documentation); this pins the behaviour so
        // that a change is deliberate.
        let src = "macro_rules! on { ($t:meta) => { #[cfg($t)] fn f() {} }; }\n\
                   fn g() -> bool { std::env::consts::OS == \"windows\" }\n";
        assert!(find_os_cfg(src).is_empty());
    }

    #[test]
    fn allow_list_grants_scopes_by_directory() {
        assert_eq!(scope_of("crates/console-pty/src/lib.rs"), Some(Scope::Full));
        assert_eq!(scope_of("crates/console-platform/Cargo.toml"), Some(Scope::Full));
        assert_eq!(scope_of("xtask/src/bootstrap.rs"), Some(Scope::Full));
        assert_eq!(scope_of("apps/console/src/main.rs"), Some(Scope::GuiGlue));
        assert_eq!(scope_of("apps/console-wsl-agent/src/main.rs"), Some(Scope::Full));
        assert_eq!(scope_of("integration-tests/tests/scenarios.rs"), Some(Scope::Full));
        assert_eq!(scope_of("benchmarks/src/lib.rs"), Some(Scope::Full));
        // Retired crates and apps have no exception any more.
        for retired in
            ["crates/console-shell/tests/live/rekey.rs", "apps/console-wsl-host/src/main.rs"]
        {
            assert_eq!(scope_of(retired), None, "{retired}");
            let found = check(
                retired,
                "#[cfg(windows)]
fn f() {}
",
            );
            assert_eq!(found.len(), 1, "{retired}: {found:#?}");
        }
        // A sibling whose name merely starts the same is not covered.
        assert_eq!(scope_of("apps/consoled/src/main.rs"), None);
        assert_eq!(scope_of("crates/console-pty-extra/src/lib.rs"), None);
        assert_eq!(scope_of("crates/console-domain/src/lib.rs"), None);
        // The pure crates and the client get no exception either.
        for name in ["console-text", "console-document-view", "console-client", "console-kernel"] {
            assert_eq!(scope_of(&format!("crates/{name}/src/lib.rs")), None, "{name}");
        }
    }

    #[test]
    fn cfg_in_a_forbidden_crate_is_an_error() {
        let found = check("crates/console-domain/src/env.rs", "\n#[cfg(windows)]\nfn f() {}\n");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].severity, Severity::Error);
        assert_eq!(
            found[0].to_string(),
            "crates/console-domain/src/env.rs:2: os-cfg: cfg(windows) outside the adapter crates"
        );
    }

    #[test]
    fn cfg_in_an_adapter_crate_passes() {
        let src = "#[cfg(windows)]\nmod windows;\n#[cfg(unix)]\nmod unix;\n";
        assert!(check("crates/console-platform/src/ipc/mod.rs", src).is_empty());
        assert!(
            check("crates/console-domain/src/env.rs", "#[cfg(test)]\nmod tests {}\n").is_empty()
        );
    }

    #[test]
    fn cfg_in_a_gui_crate_is_a_warning() {
        let found =
            check("crates/console-ui/src/lib.rs", "#[cfg(target_os = \"macos\")]\nfn f() {}\n");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].severity, Severity::Warning);
    }

    #[test]
    fn manifest_tables_follow_the_allow_list() {
        let manifest =
            "[dependencies]\n\n[target.'cfg(windows)'.dependencies]\nwindows = \"0.62\"\n";
        assert!(check("crates/console-pty/Cargo.toml", manifest).is_empty());
        assert!(check("crates/console-ui/Cargo.toml", manifest).is_empty());
        let found = check("crates/console-store/Cargo.toml", manifest);
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].line, found[0].severity), (3, Severity::Error));
    }

    #[test]
    fn other_file_types_are_not_scanned() {
        assert!(check("docs/notes.md", "#[cfg(windows)]").is_empty());
    }
}

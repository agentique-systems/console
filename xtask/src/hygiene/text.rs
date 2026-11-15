//! Rule 5: line endings (spec §11.4 "Repository hygiene", §5.4 shell-integration scripts).

use super::{Rule, Violation};

/// Extensions of POSIX shell scripts. A carriage return in one of these breaks the script
/// under bash, zsh, and fish, also in WSL2 and MSYS2.
pub(crate) const SCRIPT_EXTENSIONS: &[&str] = &["sh", "bash", "zsh", "fish"];

const GITATTRIBUTES: &str = ".gitattributes";

/// True when `path` has one of the [`SCRIPT_EXTENSIONS`].
pub(crate) fn is_script_path(path: &str) -> bool {
    extension(path).is_some_and(|ext| SCRIPT_EXTENSIONS.contains(&ext))
}

/// The text after the last dot of the file name, if the name has a dot.
pub(crate) fn extension(path: &str) -> Option<&str> {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.').map(|(_, ext)| ext)
}

/// True when the file must have LF line endings: a POSIX shell script by extension, or any
/// file that starts with `#!` (a CR after the interpreter name makes the kernel fail to find
/// it).
pub(crate) fn needs_lf(path: &str, first_bytes: &[u8]) -> bool {
    is_script_path(path) || first_bytes.starts_with(b"#!")
}

/// Reports the first carriage return in a file that [`needs_lf`].
pub(crate) fn carriage_returns(path: &str, bytes: &[u8]) -> Option<Violation> {
    let at = bytes.iter().position(|&b| b == b'\r')?;
    let line = bytes[..at].iter().filter(|&&b| b == b'\n').count() + 1;
    let detail = "carriage return in a script that must use LF line endings".to_string();
    Some(Violation::error(Rule::LineEndings, path, line, detail))
}

/// One attribute requirement for `.gitattributes`.
struct Required {
    /// The exact pattern of the rule, for example `*.sh`.
    pattern: &'static str,
    /// Attributes that must all be set on the last rule for `pattern`.
    attributes: &'static [&'static str],
    /// `-text` (byte-exact) is accepted instead of `attributes`.
    or_binary: bool,
}

/// The `.gitattributes` rules that spec §11.4 requires: LF by default, and POSIX shell scripts
/// explicitly LF (or byte-exact) so that builds and tests never depend on `core.autocrlf`.
const REQUIRED: &[Required] = &[
    Required { pattern: "*", attributes: &["text=auto", "eol=lf"], or_binary: false },
    Required { pattern: "*.sh", attributes: &["eol=lf"], or_binary: true },
    Required { pattern: "*.bash", attributes: &["eol=lf"], or_binary: true },
    Required { pattern: "*.zsh", attributes: &["eol=lf"], or_binary: true },
    Required { pattern: "*.fish", attributes: &["eol=lf"], or_binary: true },
];

/// Windows-only scripts need CRLF (spec §11.4). Required only when such files are tracked.
const REQUIRED_IF_TRACKED: &[(&str, Required)] = &[
    ("cmd", Required { pattern: "*.cmd", attributes: &["eol=crlf"], or_binary: true }),
    ("bat", Required { pattern: "*.bat", attributes: &["eol=crlf"], or_binary: true }),
];

/// Checks that `.gitattributes` exists and contains the required rules. `content` is `None`
/// when the file is missing; `paths` are the tracked paths.
pub(crate) fn gitattributes(content: Option<&str>, paths: &[&str]) -> Vec<Violation> {
    let Some(content) = content else {
        let detail = "file is missing; it must fix line endings (`* text=auto eol=lf`)".to_string();
        return vec![Violation::error(Rule::LineEndings, GITATTRIBUTES, 1, detail)];
    };
    // (line, pattern, attributes). Later rules override earlier ones, as in Git.
    let rules: Vec<(usize, &str, Vec<&str>)> = content
        .lines()
        .enumerate()
        .filter_map(|(n, line)| {
            let mut words = line.split_whitespace();
            let pattern = words.next().filter(|p| !p.starts_with('#'))?;
            Some((n + 1, pattern, words.collect()))
        })
        .collect();

    let conditional = REQUIRED_IF_TRACKED.iter().filter_map(|(ext, required)| {
        let tracked =
            paths.iter().any(|p| extension(p).is_some_and(|e| e.eq_ignore_ascii_case(ext)));
        tracked.then_some(required)
    });
    REQUIRED
        .iter()
        .chain(conditional)
        .filter_map(|required| {
            let wanted = required.attributes.join(" ");
            let Some((line, _, attributes)) =
                rules.iter().rev().find(|(_, p, _)| *p == required.pattern)
            else {
                let detail = format!("missing rule `{} {wanted}`", required.pattern);
                return Some(Violation::error(Rule::LineEndings, GITATTRIBUTES, 1, detail));
            };
            let complete = required.attributes.iter().all(|a| attributes.contains(a));
            let binary =
                required.or_binary && attributes.iter().any(|a| *a == "-text" || *a == "binary");
            (!complete && !binary).then(|| {
                let detail = format!("rule for `{}` must set `{wanted}`", required.pattern);
                Violation::error(Rule::LineEndings, GITATTRIBUTES, *line, detail)
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = "# comment\n* text=auto eol=lf\n\n*.sh   text eol=lf\n*.bash text eol=lf\n*.zsh  text eol=lf\n*.fish text eol=lf\n*.cmd text eol=crlf\n*.bat text eol=crlf\nfixtures/** -text\n";

    fn rendered(found: Vec<Violation>) -> Vec<String> {
        found.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn script_paths_are_recognised_by_extension() {
        for path in ["a.sh", "shell/console.bash", "shell/console.zsh", "shell/console.fish"] {
            assert!(is_script_path(path), "{path}");
        }
        for path in ["a.ps1", "sh", "dir.sh/readme.md", "a.sh.txt", "scripts/cargo-slot"] {
            assert!(!is_script_path(path), "{path}");
        }
    }

    #[test]
    fn shebang_files_need_lf_whatever_their_name() {
        assert!(needs_lf("scripts/cargo-slot", b"#!/usr/bin/env bash\n"));
        assert!(needs_lf("a.sh", b"echo hi\n"));
        assert!(!needs_lf("scripts/build.ps1", b"$x = 1\r\n"));
        assert!(!needs_lf("README.md", b"# Console\n"));
    }

    #[test]
    fn lf_only_script_passes() {
        assert_eq!(carriage_returns("a.sh", b"#!/bin/sh\necho hi\n"), None);
    }

    #[test]
    fn cr_in_a_script_is_a_violation_at_its_line() {
        let found = carriage_returns(
            "shell/console.sh",
            b"#!/bin/sh\necho one\necho two\r\necho three\r\n",
        );
        assert_eq!(
            found.map(|v| v.to_string()).as_deref(),
            Some(
                "shell/console.sh:3: line-endings: carriage return in a script that must use LF line endings"
            )
        );
    }

    #[test]
    fn good_gitattributes_passes() {
        assert_eq!(rendered(gitattributes(Some(GOOD), &["a.sh", "run.cmd"])), Vec::<String>::new());
    }

    #[test]
    fn missing_gitattributes_is_a_violation() {
        assert_eq!(
            rendered(gitattributes(None, &[])),
            [
                ".gitattributes:1: line-endings: file is missing; it must fix line endings (`* text=auto eol=lf`)"
            ]
        );
    }

    #[test]
    fn missing_default_rule_is_a_violation() {
        let content = GOOD.replace("* text=auto eol=lf\n", "* text=auto\n");
        assert_eq!(
            rendered(gitattributes(Some(&content), &[])),
            [".gitattributes:2: line-endings: rule for `*` must set `text=auto eol=lf`"]
        );
    }

    #[test]
    fn missing_shell_rule_is_a_violation() {
        let content = GOOD.replace("*.zsh  text eol=lf\n", "");
        assert_eq!(
            rendered(gitattributes(Some(&content), &[])),
            [".gitattributes:1: line-endings: missing rule `*.zsh eol=lf`"]
        );
    }

    #[test]
    fn a_later_rule_overrides_an_earlier_one() {
        let content = format!("{GOOD}*.sh text eol=crlf\n");
        assert_eq!(
            rendered(gitattributes(Some(&content), &[])),
            [".gitattributes:11: line-endings: rule for `*.sh` must set `eol=lf`"]
        );
    }

    #[test]
    fn byte_exact_shell_scripts_are_accepted() {
        let content = GOOD.replace("*.fish text eol=lf", "*.fish -text");
        assert!(gitattributes(Some(&content), &[]).is_empty());
    }

    #[test]
    fn crlf_rules_are_required_only_when_such_files_are_tracked() {
        let content = GOOD.replace("*.cmd text eol=crlf\n", "");
        assert!(gitattributes(Some(&content), &["a.sh", "docs/x.md"]).is_empty());
        assert_eq!(
            rendered(gitattributes(Some(&content), &["shell/Init.CMD"])),
            [".gitattributes:1: line-endings: missing rule `*.cmd eol=crlf`"]
        );
    }
}

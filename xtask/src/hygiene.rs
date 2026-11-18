//! `cargo xtask hygiene`: repository and architecture rules, checked mechanically
//! (spec §11.4 "Repository hygiene", §11.1 rule 4, §12 dependency direction, §21 item 3).
//!
//! Nine rules, each in its own function so it can be tested on in-memory data:
//!
//! | Rule id | What it enforces |
//! |---|---|
//! | `symlink` | no tracked symbolic links |
//! | `case-collision` | no two tracked names that differ only in ASCII case |
//! | `windows-name` | no reserved device names, trailing dots or spaces, or forbidden characters |
//! | `path-length` | repository-relative paths of at most 140 characters |
//! | `line-endings` | LF in shell scripts; the required `.gitattributes` rules |
//! | `os-cfg` | OS-specific `cfg` only in the adapter crates |
//! | `dep-direction` | the crate dependency direction of spec §12 |
//! | `unfinished` | no `todo!`, untagged `unimplemented!`, or unjustified `#[ignore]` |
//! | `policy-override` | no PowerShell execution-policy override in source and script files |
//!
//! Only files tracked by Git (the index) are checked; `git add` a new file to include it.
//! File contents are read from the working tree, because that is what the build embeds and
//! what shells run: a stale CRLF working copy of a script is a real defect on that machine.

use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::{self, Read as _, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, bail};

mod deps;
mod lex;
mod markers;
mod oscfg;
mod paths;
mod policy;
mod text;

/// Arguments for `cargo xtask hygiene`.
#[derive(clap::Args)]
pub struct Args {
    /// Print how to fix each kind of violation that was found.
    #[arg(long)]
    fix_hints: bool,
}

/// Runs `cargo xtask hygiene`: prints every violation as `path:line: rule: detail` and fails
/// when there is at least one (spec §11.4: "A CI check enforces this").
pub fn run(args: Args) -> anyhow::Result<()> {
    let report = check_repo(&workspace_root())?;
    report.write(&mut io::stdout().lock(), args.fix_hints)?;
    let errors = report.errors().count();
    if errors > 0 {
        bail!("hygiene: {errors} violation(s)");
    }
    Ok(())
}

/// Runs the hygiene checks as a step of `cargo xtask ci` and returns the step's exit code.
pub(crate) fn run_step() -> i32 {
    let outcome = check_repo(&workspace_root()).and_then(|report| {
        report.write(&mut io::stdout().lock(), false)?;
        Ok(report.errors().count())
    });
    match outcome {
        Ok(0) => 0,
        Ok(_) => 1,
        Err(error) => {
            eprintln!("hygiene: {error:#}");
            1
        }
    }
}

/// The hygiene rules, in the order of the work-package brief.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Rule {
    /// Rule 1: no tracked symbolic links.
    Symlink,
    /// Rule 2: no names that differ only in case.
    CaseCollision,
    /// Rule 3: names are valid on Windows.
    WindowsName,
    /// Rule 4: paths are short.
    PathLength,
    /// Rule 5: LF in shell scripts and the required `.gitattributes` rules.
    LineEndings,
    /// Rule 6: OS-specific `cfg` only in the adapter crates.
    OsCfg,
    /// Rule 7: dependency direction.
    DepDirection,
    /// Rule 8: no unfinished markers.
    Unfinished,
    /// Rule 9: no execution-policy override (STATUS F-53).
    PolicyOverride,
}

impl Rule {
    /// Every rule, for iteration.
    pub(crate) const ALL: [Rule; 9] = [
        Rule::Symlink,
        Rule::CaseCollision,
        Rule::WindowsName,
        Rule::PathLength,
        Rule::LineEndings,
        Rule::OsCfg,
        Rule::DepDirection,
        Rule::Unfinished,
        Rule::PolicyOverride,
    ];

    /// The short name printed in `path:line: rule: detail`.
    pub(crate) fn id(self) -> &'static str {
        match self {
            Rule::Symlink => "symlink",
            Rule::CaseCollision => "case-collision",
            Rule::WindowsName => "windows-name",
            Rule::PathLength => "path-length",
            Rule::LineEndings => "line-endings",
            Rule::OsCfg => "os-cfg",
            Rule::DepDirection => "dep-direction",
            Rule::Unfinished => "unfinished",
            Rule::PolicyOverride => "policy-override",
        }
    }

    /// How to fix a violation of this rule (printed by `--fix-hints`).
    pub(crate) fn hint(self) -> &'static str {
        match self {
            Rule::Symlink => {
                "replace the link with a real file, or generate it in a cargo xtask (spec §11.4)"
            }
            Rule::CaseCollision => {
                "rename one of the entries with `git mv`; Windows and macOS cannot hold both"
            }
            Rule::WindowsName => {
                "rename the entry with `git mv`; Windows cannot create this name (spec §11.4)"
            }
            Rule::PathLength => {
                "shorten directory or file names; the limit keeps builds working without long-path \
                 support on Windows"
            }
            Rule::LineEndings => {
                "convert the script to LF and keep `* text=auto eol=lf` plus the `*.sh`, `*.bash`, \
                 `*.zsh`, `*.fish` `eol=lf` rules in .gitattributes; if `git ls-files --eol <path>` \
                 shows `i/lf w/crlf`, only the working copy is stale (checked out before \
                 .gitattributes existed): delete the file and run `git checkout -- <path>`"
            }
            Rule::OsCfg => {
                "move the OS-specific code behind an API in console-platform or console-pty; a new \
                 exception needs an ADR and an entry in OS_CFG_ALLOW (xtask/src/hygiene/oscfg.rs)"
            }
            Rule::DepDirection => {
                "remove the dependency or move the code to the side of the boundary where it \
                 belongs (spec §12); the table is RULES in xtask/src/hygiene/deps.rs"
            }
            Rule::Unfinished => {
                "finish the code; a skipped test needs a `// STATUS: <reason>` comment on or above \
                 `#[ignore]`; a work-package stub is `unimplemented!(\"WP <id>\")`"
            }
            Rule::PolicyOverride => {
                "start PowerShell without a policy switch, without an encoded command, and \
                 without setting PSExecutionPolicyPreference: the script runs under the \
                 machine's execution policy, and a tool or test removes an inherited \
                 PSExecutionPolicyPreference and prints `SKIP: <reason>` when the policy refuses \
                 it (STATUS F-53, COMMON.md); spell a cmdlet's encoding parameter out; a line \
                 that must hold a switch as data, or a test under a stricter policy, needs a \
                 line entry with its reason in POLICY_ALLOW (xtask/src/hygiene/policy.rs); \
                 remove an entry with the line it names"
            }
        }
    }
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

/// Whether a finding fails the check.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Severity {
    /// Fails `cargo xtask hygiene`.
    Error,
    /// Listed, but does not fail (work-package stubs; `cfg` in GPUI glue).
    Warning,
}

/// One finding. Displays as `path:line: rule: detail`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Violation {
    /// The rule that was broken.
    pub rule: Rule,
    /// Whether it fails the check.
    pub severity: Severity,
    /// Repository-relative path with `/` separators.
    pub path: String,
    /// 1-based line; 1 when the finding is about the whole file.
    pub line: usize,
    /// What is wrong.
    pub detail: String,
}

impl Violation {
    /// A finding that fails the check.
    pub(crate) fn error(rule: Rule, path: &str, line: usize, detail: String) -> Self {
        Self { rule, severity: Severity::Error, path: path.to_string(), line, detail }
    }

    /// A finding that is only listed.
    pub(crate) fn warning(rule: Rule, path: &str, line: usize, detail: String) -> Self {
        Self { rule, severity: Severity::Warning, path: path.to_string(), line, detail }
    }
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}: {}: {}", self.path, self.line, self.rule, self.detail)
    }
}

/// One entry of the Git index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TrackedFile {
    /// Git file mode, for example `100644`.
    pub mode: String,
    /// Repository-relative path with `/` separators.
    pub path: String,
}

impl TrackedFile {
    /// True for a symbolic link (Git mode `120000`).
    pub(crate) fn is_symlink(&self) -> bool {
        self.mode == "120000"
    }
}

/// The result of a hygiene run.
#[derive(Debug)]
pub(crate) struct Report {
    /// Number of tracked files that were checked.
    pub files: usize,
    /// Errors and warnings, sorted by path and line.
    pub findings: Vec<Violation>,
}

impl Report {
    /// The findings that fail the check.
    pub(crate) fn errors(&self) -> impl Iterator<Item = &Violation> {
        self.findings.iter().filter(|v| v.severity == Severity::Error)
    }

    /// The findings that are only listed.
    pub(crate) fn warnings(&self) -> impl Iterator<Item = &Violation> {
        self.findings.iter().filter(|v| v.severity == Severity::Warning)
    }

    /// Prints warnings, then violations as `path:line: rule: detail`, then optional fix hints,
    /// then a one-line summary.
    pub(crate) fn write(&self, out: &mut dyn Write, fix_hints: bool) -> io::Result<()> {
        for warning in self.warnings() {
            writeln!(out, "warning: {warning}")?;
        }
        for error in self.errors() {
            writeln!(out, "{error}")?;
        }
        if fix_hints {
            for rule in Rule::ALL {
                if self.findings.iter().any(|v| v.rule == rule) {
                    writeln!(out, "hint: {rule}: {}", rule.hint())?;
                }
            }
        }
        let (errors, warnings) = (self.errors().count(), self.warnings().count());
        let verdict = if errors == 0 { "ok" } else { "FAILED" };
        writeln!(
            out,
            "hygiene: {verdict}: {} tracked files, {errors} violation(s), {warnings} warning(s)",
            self.files
        )
    }
}

/// The cargo executable to use for nested calls: the one that runs this xtask, else `cargo`
/// from `PATH`.
pub(crate) fn cargo() -> OsString {
    std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"))
}

/// The workspace root: the parent of the `xtask` package directory. `cargo run` and
/// `cargo test` export `CARGO_MANIFEST_DIR` at run time; the compile-time value is the
/// fallback when the binary is started by hand.
pub(crate) fn workspace_root() -> PathBuf {
    let manifest_dir = std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.ends_with("xtask") && dir.join("Cargo.toml").is_file())
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
    manifest_dir.parent().map_or_else(|| manifest_dir.clone(), Path::to_path_buf)
}

/// Runs every rule on the repository at `root`.
pub(crate) fn check_repo(root: &Path) -> anyhow::Result<Report> {
    let files = tracked_files(root)?;
    let mut findings = check_tree(root, &files);
    let paths: Vec<&str> = files.iter().map(|file| file.path.as_str()).collect();
    findings.extend(policy::check_allow_list(root, &paths));
    let graph = deps::Graph::from_metadata(&cargo_metadata(root)?)?;
    let manifest_text = |path: &str| fs::read_to_string(root.join(path)).ok();
    findings.extend(deps::check(&graph, deps::RULES, &manifest_text));
    findings.sort_by(|a, b| (&a.path, a.line, a.rule).cmp(&(&b.path, b.line, b.rule)));
    Ok(Report { files: files.len(), findings })
}

/// Rules 1–6, 8, and 9: everything that needs only the tracked paths and the file contents.
pub(crate) fn check_tree(root: &Path, files: &[TrackedFile]) -> Vec<Violation> {
    let paths: Vec<&str> = files.iter().map(|file| file.path.as_str()).collect();
    let mut found = paths::symlinks(files);
    found.extend(paths::case_collisions(&paths));
    found.extend(paths::windows_names(&paths));
    found.extend(paths::path_lengths(&paths));
    let attributes = fs::read_to_string(root.join(".gitattributes")).ok();
    found.extend(text::gitattributes(attributes.as_deref(), &paths));
    for file in files.iter().filter(|file| !file.is_symlink()) {
        found.extend(check_file(root, &file.path));
    }
    found
}

/// The content rules (5, 6, 8, 9) for one tracked file.
fn check_file(root: &Path, path: &str) -> Vec<Violation> {
    let full = root.join(path);
    let is_rust = path.ends_with(".rs");
    let is_manifest = path.rsplit('/').next() == Some("Cargo.toml");
    let mut head = [0u8; 2];
    let head_len = fs::File::open(&full).and_then(|mut file| file.read(&mut head)).unwrap_or(0);
    let needs_lf = text::needs_lf(path, &head[..head_len]);
    let has_launch_lines = policy::in_scope(path, &head[..head_len]);
    if !(is_rust || is_manifest || needs_lf || has_launch_lines) {
        return Vec::new();
    }
    // A tracked file can be absent from the working tree (deleted but not yet committed).
    let Ok(bytes) = fs::read(&full) else { return Vec::new() };
    let mut found = Vec::new();
    if needs_lf {
        found.extend(text::carriage_returns(path, &bytes));
    }
    // Vendored upstream crates are dependencies kept byte-for-byte as upstream plus a recorded
    // diff (ADR-110): Console's own code rules do not apply to them, as to any dependency.
    if (is_rust || is_manifest || has_launch_lines) && !is_vendored(path) {
        let source = String::from_utf8_lossy(&bytes);
        if is_rust || is_manifest {
            found.extend(oscfg::check(path, &source));
        }
        if is_rust {
            found.extend(markers::check(path, &source));
        }
        if has_launch_lines {
            found.extend(policy::check(path, &source));
        }
    }
    found
}

/// The directory of vendored, patched upstream crates (root `[patch]`, ADR-110).
const VENDOR_DIR: &str = "vendor/";

/// True for a file of a vendored upstream crate: only the path and line-ending rules apply.
fn is_vendored(path: &str) -> bool {
    path.starts_with(VENDOR_DIR)
}

/// The files in the Git index of the repository at `root`.
fn tracked_files(root: &Path) -> anyhow::Result<Vec<TrackedFile>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-s", "-z"])
        .output()
        .context("failed to run `git ls-files` (is Git installed?)")?;
    if !output.status.success() {
        bail!("`git ls-files -s -z` failed: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(parse_ls_files(&output.stdout))
}

/// Parses `git ls-files -s -z`: NUL-separated `<mode> <object> <stage>\t<path>` entries.
/// During a merge a path has one entry per stage; it is reported once.
fn parse_ls_files(stdout: &[u8]) -> Vec<TrackedFile> {
    let mut files: Vec<TrackedFile> = stdout
        .split(|&byte| byte == 0)
        .filter_map(|entry| {
            let entry = String::from_utf8_lossy(entry);
            let (meta, path) = entry.split_once('\t')?;
            let mode = meta.split(' ').next()?;
            Some(TrackedFile { mode: mode.to_string(), path: path.to_string() })
        })
        .collect();
    files.dedup_by(|later, earlier| later.path == earlier.path);
    files
}

/// The resolved dependency graph of the workspace, for every platform.
fn cargo_metadata(root: &Path) -> anyhow::Result<serde_json::Value> {
    cargo_metadata_with(root, ALL_FEATURES)
}

/// Without `--all-features` cargo resolves only the default features, and an optional
/// dependency behind a non-default feature would be invisible to rule 7.
const ALL_FEATURES: &[&str] = &["--all-features"];

/// Runs `cargo metadata` with the given feature-selection arguments.
fn cargo_metadata_with(root: &Path, feature_args: &[&str]) -> anyhow::Result<serde_json::Value> {
    // `--locked`: a hygiene check must not rewrite Cargo.lock.
    let output = Command::new(cargo())
        .args(["metadata", "--format-version", "1", "--locked"])
        .args(feature_args)
        .current_dir(root)
        .output()
        .context("failed to run `cargo metadata`")?;
    if !output.status.success() {
        bail!(
            "`cargo metadata --locked` failed:\n{}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    serde_json::from_slice(&output.stdout).context("`cargo metadata` printed invalid JSON")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `.gitattributes` that keeps every fixture's scripts LF. Shared with the rules' own
    /// test modules (`policy`).
    pub(super) const GITATTRIBUTES: &str = "* text=auto eol=lf\n*.sh text eol=lf\n*.bash text eol=lf\n*.zsh text eol=lf\n*.fish text eol=lf\n";

    fn tracked(path: &str) -> TrackedFile {
        TrackedFile { mode: "100644".to_string(), path: path.to_string() }
    }

    /// Writes `files` below a fresh temporary directory and returns it with the matching
    /// tracked-file list. Only names that are valid on every platform are created.
    pub(super) fn fixture(files: &[(&str, &[u8])]) -> (tempfile::TempDir, Vec<TrackedFile>) {
        let dir = tempfile::tempdir().expect("create a temporary directory");
        for (path, content) in files {
            let full = dir.path().join(path);
            fs::create_dir_all(full.parent().expect("fixture paths have a parent"))
                .expect("create directories");
            fs::write(&full, content).expect("write a fixture file");
        }
        let tracked = files.iter().map(|(path, _)| tracked(path)).collect();
        (dir, tracked)
    }

    /// The findings as printed, sorted.
    pub(super) fn rendered(found: &[Violation]) -> Vec<String> {
        let mut lines: Vec<String> = found
            .iter()
            .map(|v| match v.severity {
                Severity::Error => v.to_string(),
                Severity::Warning => format!("warning: {v}"),
            })
            .collect();
        lines.sort();
        lines
    }

    #[test]
    fn a_clean_tree_passes() {
        let (dir, files) = fixture(&[
            (".gitattributes", GITATTRIBUTES.as_bytes()),
            ("Cargo.toml", b"[workspace]\nmembers = [\"crates/*\"]\n"),
            ("crates/console-domain/Cargo.toml", b"[package]\nname = \"console-domain\"\n"),
            ("crates/console-domain/src/lib.rs", b"//! Docs mention #[cfg(windows)] and todo!().\n#[cfg(test)]\nmod tests {}\n"),
            ("crates/console-pty/Cargo.toml", b"[package]\nname = \"console-pty\"\n\n[target.'cfg(windows)'.dependencies]\nwindows = \"0.62\"\n"),
            ("crates/console-pty/src/lib.rs", b"#[cfg(windows)]\nmod conpty;\n#[cfg(unix)]\nmod posix;\n"),
            ("shell/console.sh", b"#!/bin/sh\necho hi\n"),
            ("scripts/run", b"#!/usr/bin/env bash\nexec true\n"),
            ("scripts/build.ps1", b"Write-Output 'hi'\r\n"),
        ]);
        assert_eq!(rendered(&check_tree(dir.path(), &files)), Vec::<String>::new());
    }

    #[test]
    fn vendored_crates_get_only_the_path_and_line_ending_rules() {
        let upstream = b"#[cfg(windows)]\nfn f() {\n    unimplemented!()\n}\n";
        let (dir, files) = fixture(&[
            (".gitattributes", GITATTRIBUTES.as_bytes()),
            ("vendor/gpui_windows/src/events.rs", upstream),
            ("vendor/gpui_windows/Cargo.toml", b"[package]\nname = \"gpui_windows\"\n\n[target.'cfg(windows)'.dependencies]\nwindows = \"0.62\"\n"),
            ("crates/console-domain/src/lib.rs", upstream),
        ]);
        let found = rendered(&check_tree(dir.path(), &files));
        assert!(found.iter().all(|line| !line.starts_with("vendor/")), "{found:?}");
        assert!(found.iter().any(|line| line.starts_with("crates/console-domain/")), "{found:?}");

        let (dir, files) = fixture(&[
            (".gitattributes", GITATTRIBUTES.as_bytes()),
            ("vendor/x/run.sh", b"#!/bin/sh\r\necho hi\r\n"),
        ]);
        let found = rendered(&check_tree(dir.path(), &files));
        assert!(found.iter().any(|line| line.starts_with("vendor/x/run.sh")), "{found:?}");
    }

    #[test]
    fn violations_in_file_contents_are_found() {
        let (dir, mut files) = fixture(&[
            (".gitattributes", GITATTRIBUTES.as_bytes()),
            ("crates/console-domain/src/lib.rs", b"#[cfg(windows)]\nfn f() {\n    todo!()\n}\n"),
            ("crates/console-store/Cargo.toml", b"[package]\nname = \"console-store\"\n\n[target.'cfg(unix)'.dependencies]\nrustix = \"1\"\n"),
            ("crates/console-ui/src/lib.rs", b"#[cfg(target_os = \"linux\")]\nfn wayland() {}\n"),
            ("crates/console-pty/src/lib.rs", b"#[test]\n#[ignore]\nfn slow() {}\nfn stub() { unimplemented!(\"WP M0-04\") }\n"),
            ("shell/console.zsh", b"echo one\necho two\r\n"),
            ("scripts/run", b"#!/usr/bin/env bash\r\nexec true\r\n"),
            ("docs/notes.md", b"todo!() and #[cfg(unix)] in prose\r\n"),
        ]);
        // Tracked, but deleted from the working tree: skipped, not an error.
        files.push(tracked("crates/console-domain/src/gone.rs"));
        assert_eq!(
            rendered(&check_tree(dir.path(), &files)),
            [
                "crates/console-domain/src/lib.rs:1: os-cfg: cfg(windows) outside the adapter crates",
                "crates/console-domain/src/lib.rs:3: unfinished: todo!() left in the code",
                "crates/console-pty/src/lib.rs:2: unfinished: #[ignore] without a `STATUS:` comment on the same or previous line",
                "crates/console-store/Cargo.toml:4: os-cfg: platform-specific manifest table [target.'cfg(unix)'.dependencies] outside the adapter crates",
                "scripts/run:1: line-endings: carriage return in a script that must use LF line endings",
                "shell/console.zsh:2: line-endings: carriage return in a script that must use LF line endings",
                "warning: crates/console-pty/src/lib.rs:4: unfinished: stub: unimplemented!(\"WP M0-04\")",
                "warning: crates/console-ui/src/lib.rs:1: os-cfg: cfg(target_os = \"linux\") (allowed for GPUI glue only, ADR-016)",
            ]
        );
    }

    #[test]
    fn path_rules_run_on_the_tracked_list_without_touching_the_disk() {
        // None of these files exist: Windows could not even create most of them.
        let dir = tempfile::tempdir().expect("create a temporary directory");
        fs::write(dir.path().join(".gitattributes"), GITATTRIBUTES).expect("write .gitattributes");
        let long = format!("docs/{}.md", "x".repeat(140));
        let files = [
            tracked("docs/Guide.md"),
            tracked("docs/guide.md"),
            tracked("fixtures/NUL.txt"),
            tracked("crates/aux/mod.rs"),
            tracked("docs/trailing."),
            tracked(&long),
            TrackedFile { mode: "120000".to_string(), path: "docs/latest".to_string() },
        ];
        let found = check_tree(dir.path(), &files);
        let rules: Vec<Rule> = found.iter().map(|v| v.rule).collect();
        assert_eq!(
            rules,
            [
                Rule::Symlink,
                Rule::CaseCollision,
                Rule::WindowsName,
                Rule::WindowsName,
                Rule::WindowsName,
                Rule::PathLength
            ],
            "{found:#?}"
        );
    }

    #[test]
    fn a_missing_gitattributes_file_is_a_violation() {
        let (dir, files) = fixture(&[("README.md", b"# Console\n")]);
        assert_eq!(
            rendered(&check_tree(dir.path(), &files)),
            [
                ".gitattributes:1: line-endings: file is missing; it must fix line endings (`* text=auto eol=lf`)"
            ]
        );
    }

    #[test]
    fn ls_files_output_is_parsed() {
        let stdout = b"100644 1f2e 0\tREADME.md\x00120000 9a8b 0\tdocs/latest\x00100755 77aa 0\tscripts/cargo-slot\x00\
                       100644 aaaa 1\tsrc/conflict.rs\x00100644 bbbb 2\tsrc/conflict.rs\x00100644 cccc 3\tsrc/conflict.rs\x00\
                       100644 dddd 0\tdocs/with space.md\x00";
        let files = parse_ls_files(stdout);
        let listed: Vec<(&str, &str)> =
            files.iter().map(|f| (f.mode.as_str(), f.path.as_str())).collect();
        assert_eq!(
            listed,
            [
                ("100644", "README.md"),
                ("120000", "docs/latest"),
                ("100755", "scripts/cargo-slot"),
                ("100644", "src/conflict.rs"),
                ("100644", "docs/with space.md"),
            ]
        );
        assert!(files[1].is_symlink() && !files[0].is_symlink());
    }

    fn report() -> Report {
        Report {
            files: 3,
            findings: vec![
                Violation::error(
                    Rule::Unfinished,
                    "a.rs",
                    7,
                    "todo!() left in the code".to_string(),
                ),
                Violation::warning(
                    Rule::Unfinished,
                    "b.rs",
                    2,
                    "stub: unimplemented!(\"WP X\")".to_string(),
                ),
                Violation::error(Rule::Symlink, "link", 1, "symbolic link".to_string()),
            ],
        }
    }

    fn written(report: &Report, fix_hints: bool) -> String {
        let mut out = Vec::new();
        report.write(&mut out, fix_hints).expect("writing to a Vec cannot fail");
        String::from_utf8(out).expect("the report is UTF-8")
    }

    #[test]
    fn violations_print_as_path_line_rule_detail() {
        assert_eq!(
            written(&report(), false),
            "warning: b.rs:2: unfinished: stub: unimplemented!(\"WP X\")\n\
             a.rs:7: unfinished: todo!() left in the code\n\
             link:1: symlink: symbolic link\n\
             hygiene: FAILED: 3 tracked files, 2 violation(s), 1 warning(s)\n"
        );
    }

    #[test]
    fn fix_hints_are_printed_once_per_rule_with_findings() {
        let text = written(&report(), true);
        assert_eq!(text.matches("hint: ").count(), 2, "{text}");
        assert!(text.contains(&format!("hint: symlink: {}", Rule::Symlink.hint())));
        assert!(text.contains(&format!("hint: unfinished: {}", Rule::Unfinished.hint())));
    }

    #[test]
    fn a_report_without_errors_is_ok() {
        let clean = Report { files: 5, findings: Vec::new() };
        assert_eq!(
            written(&clean, true),
            "hygiene: ok: 5 tracked files, 0 violation(s), 0 warning(s)\n"
        );
    }

    #[test]
    fn rule_ids_are_unique_and_every_rule_has_a_hint() {
        let mut ids: Vec<&str> = Rule::ALL.iter().map(|rule| rule.id()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), Rule::ALL.len());
        assert!(Rule::ALL.iter().all(|rule| !rule.hint().is_empty()));
    }

    #[test]
    fn the_workspace_root_contains_the_xtask_package() {
        let root = workspace_root();
        assert!(root.join("xtask/src/hygiene.rs").is_file(), "{}", root.display());
        assert!(root.join("Cargo.toml").is_file());
    }

    /// A dependency behind a non-default feature is still a dependency (review finding 1).
    /// This runs the real cargo on a two-crate workspace with path dependencies only, so it
    /// needs no network: `console-domain` has an optional dependency on a local crate named
    /// `tokio`, enabled by the non-default feature `runtime`.
    #[test]
    fn optional_dependencies_behind_features_are_seen() {
        let (dir, _) = fixture(&[
            ("Cargo.toml", b"[workspace]\nresolver = \"2\"\nmembers = [\"console-domain\", \"tokio\"]\n"),
            (
                "console-domain/Cargo.toml",
                b"[package]\nname = \"console-domain\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
                  [features]\nruntime = [\"dep:tokio\"]\n\n\
                  [dependencies]\ntokio = { path = \"../tokio\", optional = true }\n",
            ),
            ("console-domain/src/lib.rs", b""),
            ("tokio/Cargo.toml", b"[package]\nname = \"tokio\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
            ("tokio/src/lib.rs", b""),
        ]);
        let locked = Command::new(cargo())
            .args(["generate-lockfile", "--offline"])
            .current_dir(dir.path())
            .output()
            .expect("cargo runs");
        assert!(locked.status.success(), "{}", String::from_utf8_lossy(&locked.stderr));

        let violations = |metadata: &serde_json::Value| -> Vec<String> {
            let graph = deps::Graph::from_metadata(metadata).expect("valid metadata");
            deps::check(&graph, deps::RULES, &|_| None).iter().map(ToString::to_string).collect()
        };
        // With default features only, the edge does not exist in the resolved graph.
        let default_features = cargo_metadata_with(dir.path(), &[]).expect("cargo metadata works");
        assert_eq!(violations(&default_features), Vec::<String>::new());
        // What hygiene really runs.
        let found = violations(&cargo_metadata(dir.path()).expect("cargo metadata works"));
        assert_eq!(found.len(), 1, "{found:#?}");
        assert!(
            found[0].starts_with(
                "console-domain/Cargo.toml:1: dep-direction: console-domain must not depend on tokio \
                 (console-domain -> tokio)"
            ),
            "{found:#?}"
        );
    }

    /// Required test 3 of WP M0-09: the repository itself passes. This runs the real `git`
    /// and `cargo metadata`, so it also covers the parsing of their actual output.
    #[test]
    fn this_repository_passes_hygiene() {
        let report = check_repo(&workspace_root()).expect("git and cargo metadata are available");
        let errors: Vec<String> = report.errors().map(ToString::to_string).collect();
        assert!(errors.is_empty(), "hygiene violations in this repository:\n{}", errors.join("\n"));
        assert!(
            report.files > 50,
            "expected the tracked files of the workspace, got {}",
            report.files
        );
    }
}

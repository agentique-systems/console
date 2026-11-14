//! Rules 1–4: path rules that keep the repository usable on Windows (spec §11.4
//! "Repository hygiene", §21 item 3). They work on path lists, never on the file system, so
//! the tests never have to create a file that Windows cannot hold.

use std::collections::{BTreeMap, BTreeSet};

use super::{Rule, TrackedFile, Violation};

/// Longest allowed repository-relative path, in characters. With a checkout directory of up
/// to about 100 characters this stays under the 260-character Windows `MAX_PATH`, so nobody
/// has to enable long paths system-wide (spec §11.4).
pub(crate) const MAX_PATH_CHARS: usize = 140;

/// Characters that Windows forbids in file names (besides control characters).
const FORBIDDEN_CHARS: &[char] = &['<', '>', ':', '"', '|', '?', '*', '\\'];

/// Rule 1: no tracked symbolic links.
pub(crate) fn symlinks(files: &[TrackedFile]) -> Vec<Violation> {
    files
        .iter()
        .filter(|file| file.is_symlink())
        .map(|file| {
            let detail = "symbolic link (not reliably checked out on Windows)".to_string();
            Violation::error(Rule::Symlink, &file.path, 1, detail)
        })
        .collect()
}

/// Rule 2: no two tracked files or directories whose names differ only in ASCII case.
pub(crate) fn case_collisions(paths: &[&str]) -> Vec<Violation> {
    // Key: (parent directory as spelled, entry name in lower case). Value: the spellings seen.
    let mut entries: BTreeMap<(&str, String), BTreeSet<&str>> = BTreeMap::new();
    for path in paths {
        let ends = path.match_indices('/').map(|(at, _)| at).chain([path.len()]);
        for end in ends {
            let entry = &path[..end];
            let (parent, name) = entry.rsplit_once('/').unwrap_or(("", entry));
            entries.entry((parent, name.to_ascii_lowercase())).or_default().insert(entry);
        }
    }
    entries
        .values()
        .filter(|spellings| spellings.len() > 1)
        .map(|spellings| {
            let mut spellings = spellings.iter();
            let first = spellings.next().copied().unwrap_or_default();
            let others = spellings.copied().collect::<Vec<_>>().join(", ");
            let detail = format!("differs only in case from {others}");
            Violation::error(Rule::CaseCollision, first, 1, detail)
        })
        .collect()
}

/// The Windows device name that `component` collides with, if any. Windows reserves these
/// names with or without an extension (`NUL.txt` is still the null device).
pub(crate) fn reserved_device(component: &str) -> Option<String> {
    let stem = component.split('.').next().unwrap_or(component).trim_end_matches(' ');
    let lower = stem.to_ascii_lowercase();
    let reserved = match lower.as_str() {
        "con" | "prn" | "aux" | "nul" | "conin$" | "conout$" => true,
        // `get` instead of `split_at`: byte 3 may be inside a multi-byte character.
        name => match (name.get(..3), name.get(3..)) {
            (Some("com" | "lpt"), Some(digit)) => matches!(digit.as_bytes(), [b'0'..=b'9']),
            _ => false,
        },
    };
    reserved.then_some(lower)
}

/// Rule 3: every path component is a valid Windows file name.
pub(crate) fn windows_names(paths: &[&str]) -> Vec<Violation> {
    let mut found = Vec::new();
    for path in paths {
        let mut problems = BTreeSet::new();
        for component in path.split('/') {
            if let Some(device) = reserved_device(component) {
                problems.insert(format!(
                    "`{component}` is the reserved Windows device name `{device}`"
                ));
            }
            if component.ends_with('.') || component.ends_with(' ') {
                problems.insert(format!("`{component}` ends with a dot or a space"));
            }
            if let Some(bad) =
                component.chars().find(|c| FORBIDDEN_CHARS.contains(c) || c.is_control())
            {
                problems.insert(format!("`{component}` contains {bad:?}, which Windows forbids"));
            }
        }
        found.extend(
            problems.into_iter().map(|detail| Violation::error(Rule::WindowsName, path, 1, detail)),
        );
    }
    found
}

/// Rule 4: repository-relative paths stay short.
pub(crate) fn path_lengths(paths: &[&str]) -> Vec<Violation> {
    paths
        .iter()
        .filter_map(|path| {
            let chars = path.chars().count();
            (chars > MAX_PATH_CHARS).then(|| {
                let detail = format!("path is {chars} characters long (limit {MAX_PATH_CHARS})");
                Violation::error(Rule::PathLength, path, 1, detail)
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rendered(found: Vec<Violation>) -> Vec<String> {
        found.iter().map(ToString::to_string).collect()
    }

    fn file(mode: &str, path: &str) -> TrackedFile {
        TrackedFile { mode: mode.to_string(), path: path.to_string() }
    }

    const CLEAN: &[&str] = &[
        "Cargo.toml",
        "README.md",
        "crates/console-domain/src/lib.rs",
        "crates/console-domain/src/console.rs",
        "docs/spec/Console_Specification_v1.2.md",
        "scripts/cargo-slot",
        ".github/workflows/ci.yml",
        "fixtures/common/a.b.c.txt",
        "docs/auxiliary.md",
        "docs/com.md",
        "docs/com10.md",
        "docs/null",
    ];

    #[test]
    fn clean_paths_pass_every_path_rule() {
        assert_eq!(rendered(case_collisions(CLEAN)), Vec::<String>::new());
        assert_eq!(rendered(windows_names(CLEAN)), Vec::<String>::new());
        assert_eq!(rendered(path_lengths(CLEAN)), Vec::<String>::new());
    }

    #[test]
    fn regular_files_and_executables_are_not_symlinks() {
        let files = [file("100644", "a.txt"), file("100755", "run"), file("160000", "submodule")];
        assert!(symlinks(&files).is_empty());
    }

    #[test]
    fn symlinks_are_violations() {
        let files = [file("100644", "a.txt"), file("120000", "docs/latest")];
        assert_eq!(
            rendered(symlinks(&files)),
            ["docs/latest:1: symlink: symbolic link (not reliably checked out on Windows)"]
        );
    }

    #[test]
    fn files_that_differ_only_in_case_collide() {
        let paths = ["docs/README.md", "docs/Readme.md", "docs/other.md"];
        assert_eq!(
            rendered(case_collisions(&paths)),
            ["docs/README.md:1: case-collision: differs only in case from docs/Readme.md"]
        );
    }

    #[test]
    fn directories_that_differ_only_in_case_collide_once() {
        let paths =
            ["Docs/a.md", "docs/a.md", "docs/b.md", "src/x/Mod.rs", "src/x/mod.rs", "src/X/z.rs"];
        assert_eq!(
            rendered(case_collisions(&paths)),
            [
                "Docs:1: case-collision: differs only in case from docs",
                "src/X:1: case-collision: differs only in case from src/x",
                "src/x/Mod.rs:1: case-collision: differs only in case from src/x/mod.rs",
            ]
        );
    }

    #[test]
    fn a_file_and_a_directory_can_collide() {
        let paths = ["Build", "build/out.txt"];
        assert_eq!(case_collisions(&paths).len(), 1);
    }

    #[test]
    fn reserved_device_names_are_detected() {
        for name in [
            "con",
            "CON",
            "prn",
            "aux",
            "AUX",
            "nul",
            "NUL.txt",
            "nul.tar.gz",
            "com1",
            "COM9.log",
            "lpt1",
            "LPT5",
            "com0",
            "Aux .txt",
            "CONIN$",
        ] {
            assert!(reserved_device(name).is_some(), "{name} is reserved on Windows");
        }
        for name in [
            "console",
            "auxiliary",
            "null",
            "com",
            "com10",
            "lpt",
            "lptx",
            "nul_",
            "_nul",
            "icon",
            "a.nul",
            "a.con.txt",
            "éé",
            "coé1",
            ".gitignore",
        ] {
            assert_eq!(reserved_device(name), None, "{name} is a fine name");
        }
    }

    #[test]
    fn reserved_names_are_violations_anywhere_in_the_path() {
        let paths = ["fixtures/NUL.txt", "crates/aux/src/lib.rs", "docs/ok.md"];
        assert_eq!(
            rendered(windows_names(&paths)),
            [
                "fixtures/NUL.txt:1: windows-name: `NUL.txt` is the reserved Windows device name `nul`",
                "crates/aux/src/lib.rs:1: windows-name: `aux` is the reserved Windows device name `aux`",
            ]
        );
    }

    #[test]
    fn trailing_dots_and_spaces_are_violations() {
        let paths = ["docs/notes.", "docs/draft /a.md", "docs/fine.md"];
        assert_eq!(
            rendered(windows_names(&paths)),
            [
                "docs/notes.:1: windows-name: `notes.` ends with a dot or a space",
                "docs/draft /a.md:1: windows-name: `draft ` ends with a dot or a space",
            ]
        );
    }

    #[test]
    fn forbidden_characters_are_violations() {
        for path in [
            "a<b",
            "a>b",
            "docs/a:b.md",
            "a\"b",
            "a|b",
            "what?.md",
            "glob*.rs",
            "back\\slash",
            "tab\tname",
        ] {
            assert_eq!(windows_names(&[path]).len(), 1, "{path:?} is not a valid Windows name");
        }
    }

    #[test]
    fn long_paths_are_violations() {
        let at_limit = format!("crates/{}", "a".repeat(MAX_PATH_CHARS - 7));
        let too_long = format!("crates/{}", "a".repeat(MAX_PATH_CHARS - 6));
        assert_eq!(at_limit.len(), MAX_PATH_CHARS);
        assert_eq!(
            rendered(path_lengths(&[&at_limit, &too_long])),
            [format!("{too_long}:1: path-length: path is 141 characters long (limit 140)")]
        );
    }

    #[test]
    fn path_length_counts_characters_not_bytes() {
        let path = "é".repeat(MAX_PATH_CHARS);
        assert!(path.len() > MAX_PATH_CHARS);
        assert!(path_lengths(&[&path]).is_empty());
    }
}

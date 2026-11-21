//! The user's key bindings (spec §10.6 "Keymaps are a separate TOML file using action names",
//! §3.1, §8.3): [`FILE_NAME`] in Console's configuration directory, `%APPDATA%\Console\` on
//! Windows, `~/Library/Application Support/Console/` on macOS, `$XDG_CONFIG_HOME/console/` on
//! Linux (a channel other than stable has its own directory, `Console-<channel>`).
//!
//! ```toml
//! # Each entry names a command and the keys that run it, in place of its default keys.
//! [bindings]
//! "workbench::SplitRight" = "ctrl-alt-d"
//! "palette::Toggle" = ["ctrl-shift-p", "f1"]
//! "workbench::ClosePane" = []          # no key; the palette still lists it
//!
//! # For one platform only (windows, linux, macos), in place of the entry above.
//! [platform.macos.bindings]
//! "workbench::SplitRight" = "cmd-d"
//! ```
//!
//! The names are the commands of the registry ([`crate::commands`]); the command palette shows
//! each command's keys. A key is written as GPUI writes it: modifiers (`ctrl`, `alt`, `shift`,
//! `cmd` or `super` or `win`, `fn`) joined to the key by `-` (`ctrl-shift-p`, `alt-left`, `f6`,
//! `pageup`); a sequence of keys is separated by spaces (`ctrl-k ctrl-s`). Text editing, the
//! sidebar's tree, a dialog's buttons and the find field keep their own keys.
//!
//! # A file with problems never stops the window (spec §10.6)
//!
//! The file is read when the window opens and by *Reload key bindings*. A file that cannot be
//! read or is not TOML changes nothing: every command keeps its default keys. An entry that
//! names no command, a value that is not a key or a list of keys, a key that does not parse, and
//! an unknown section are left out; the rest applies. Two commands given the same keys where
//! both apply are reported. All of it goes into one notice, which the window shows. A missing
//! file is no problem: the defaults apply.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use gpui::{App, Global};

use crate::commands;
use crate::daemon::display_line;

/// The keymap file's name in the configuration directory.
pub const FILE_NAME: &str = "keymap.toml";

/// The largest keymap file that is read; a larger one is a problem and changes nothing.
pub const MAX_FILE_BYTES: u64 = 256 * 1024;

/// How many problems the notice names; it counts the others.
const NOTICE_PROBLEMS: usize = 3;

/// The keys the user gives commands, by command name, in place of their defaults.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserKeymap {
    bindings: BTreeMap<String, Vec<String>>,
}

impl UserKeymap {
    /// The keys the user gives `command`, if the file names it (possibly none).
    #[must_use]
    pub fn keys(&self, command: &str) -> Option<&[String]> {
        self.bindings.get(command).map(Vec::as_slice)
    }

    /// Gives `command` the keys `keys`, in place of its defaults.
    pub fn set(&mut self, command: &str, keys: Vec<String>) {
        self.bindings.insert(command.to_owned(), keys);
    }
}

/// The section of the file for this platform: `[platform.<name>.bindings]`.
#[must_use]
pub fn platform_name() -> &'static str {
    if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    }
}

/// The platform names the file may use.
const PLATFORMS: [&str; 3] = ["windows", "linux", "macos"];

/// Reads a keymap file's text: what applies on `platform`, and its problems. `known` says
/// whether a command name exists. Problems are in the order of the file's sections, each
/// section's entries by name.
#[must_use]
pub fn parse(
    text: &str,
    platform: &str,
    known: &dyn Fn(&str) -> bool,
) -> (UserKeymap, Vec<String>) {
    let mut keymap = UserKeymap::default();
    let mut problems = Vec::new();
    let table = match text.parse::<toml::Table>() {
        Ok(table) => table,
        Err(error) => {
            let line = error.span().map(|span| line_of(text, span.start));
            let what = first_line(error.message());
            problems.push(match line {
                Some(line) => format!("line {line}: {what}"),
                None => what,
            });
            return (keymap, problems);
        }
    };
    let mut specific = UserKeymap::default();
    for (section, value) in &table {
        match (section.as_str(), value) {
            ("bindings", toml::Value::Table(entries)) => {
                read_bindings(entries, "[bindings]", known, &mut keymap, &mut problems);
            }
            ("platform", toml::Value::Table(platforms)) => {
                for (name, value) in platforms {
                    let place = format!("[platform.{name}]");
                    if !PLATFORMS.contains(&name.as_str()) {
                        problems.push(format!("{place}: not a platform (windows, linux, macos)"));
                        continue;
                    }
                    let toml::Value::Table(inner) = value else {
                        problems.push(format!("{place}: not a table"));
                        continue;
                    };
                    for (key, value) in inner {
                        let place = format!("[platform.{name}.{key}]");
                        match (key.as_str(), value) {
                            ("bindings", toml::Value::Table(entries)) => {
                                // Every platform's entries are checked; this one's apply.
                                let mut target = UserKeymap::default();
                                read_bindings(entries, &place, known, &mut target, &mut problems);
                                if name == platform {
                                    specific = target;
                                }
                            }
                            _ => problems.push(format!("{place}: not a section of a keymap")),
                        }
                    }
                }
            }
            _ => problems.push(format!("[{section}]: not a section of a keymap")),
        }
    }
    keymap.bindings.extend(specific.bindings);
    (keymap, problems)
}

/// Reads the entries of one `bindings` table into `keymap`.
fn read_bindings(
    entries: &toml::Table,
    place: &str,
    known: &dyn Fn(&str) -> bool,
    keymap: &mut UserKeymap,
    problems: &mut Vec<String>,
) {
    for (command, value) in entries {
        let name = display_line(command, 60);
        if !known(command) {
            problems.push(format!("{place}: \u{201c}{name}\u{201d} is not a command"));
            continue;
        }
        let keys: Option<Vec<&str>> = match value {
            toml::Value::String(key) => Some(vec![key.as_str()]),
            toml::Value::Array(keys) => keys.iter().map(toml::Value::as_str).collect(),
            _ => None,
        };
        let Some(keys) = keys else {
            problems.push(format!("{place}: \u{201c}{name}\u{201d} needs a key or a list of keys"));
            continue;
        };
        let mut good = Vec::new();
        for key in keys {
            if commands::parse_keys(key).is_some() {
                good.push(key.trim().to_owned());
            } else {
                let key = display_line(key, 40);
                problems.push(format!("{place}: \u{201c}{key}\u{201d} for {name} is not a key"));
            }
        }
        keymap.set(command, good);
    }
}

/// The line (from 1) of byte `offset` of `text`.
fn line_of(text: &str, offset: usize) -> usize {
    let end = offset.min(text.len());
    text.as_bytes()[..end].iter().filter(|byte| **byte == b'\n').count() + 1
}

/// The first line of a message, bounded.
fn first_line(message: &str) -> String {
    display_line(message.lines().next().unwrap_or(message), 120)
}

/// What reading the file gave.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Loaded {
    /// The keys that apply.
    pub keymap: UserKeymap,
    /// What is wrong with the file; empty for a good or a missing file.
    pub problems: Vec<String>,
}

/// Reads the keymap file at `path` ([`parse`], for this platform and the registry's commands).
/// A missing file is the empty keymap without problems.
#[must_use]
pub fn load(path: &Path) -> Loaded {
    let problem = |text: String| Loaded { keymap: UserKeymap::default(), problems: vec![text] };
    let size = match std::fs::metadata(path) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Loaded::default(),
        Err(error) => return problem(format!("it cannot be read: {error}")),
    };
    if size > MAX_FILE_BYTES {
        return problem(format!("it is larger than {} KiB", MAX_FILE_BYTES / 1024));
    }
    let text = match std::fs::read(path) {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(_) => return problem("it is not UTF-8 text".to_owned()),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Loaded::default(),
        Err(error) => return problem(format!("it cannot be read: {error}")),
    };
    let names: Vec<&'static str> =
        commands::commands().iter().map(commands::Command::name).collect();
    let known = |name: &str| names.iter().any(|known| *known == name);
    let (keymap, problems) = parse(&text, platform_name(), &known);
    Loaded { keymap, problems }
}

/// The one notice about the keymap file at `path`, if it has problems: the first few, and how
/// many more.
#[must_use]
pub fn notice(path: &Path, problems: &[String]) -> Option<String> {
    let (first, more) = match problems {
        [] => return None,
        problems if problems.len() > NOTICE_PROBLEMS => {
            (&problems[..NOTICE_PROBLEMS], problems.len() - NOTICE_PROBLEMS)
        }
        problems => (problems, 0),
    };
    let path = display_line(&path.display().to_string(), 80);
    let mut text =
        format!("Key bindings: {path} has problems; the rest applies. {}", first.join("; "));
    if more > 0 {
        text.push_str(&format!("; and {more} more"));
    }
    text.push('.');
    Some(text)
}

/// The keymap file this application reads, and the notice the window shows next.
#[derive(Default)]
struct KeymapState {
    file: Option<PathBuf>,
    notice: Option<String>,
}

impl Global for KeymapState {}

/// Binds every key of the window: the fixed keys of the input editor, the sidebar, the dialogs,
/// the find field and the palette, then the commands' keys ([`commands::bind`]) with those of
/// the keymap file at `file` in place of the defaults it names. What was bound before is
/// replaced. The notice about the file's problems, if any, is kept for [`take_notice`].
pub fn install(cx: &mut App, file: Option<&Path>) {
    let loaded = file.map(load).unwrap_or_default();
    cx.clear_key_bindings();
    crate::editor::init(cx);
    crate::workbench::init(cx);
    crate::notebook::init_find(cx);
    crate::palette::init(cx);
    let mut problems = loaded.problems;
    problems.extend(commands::bind(cx, &loaded.keymap));
    let commands = commands::commands();
    problems.extend(commands::conflicts(commands::effective_keys(&commands, &loaded.keymap)));
    let notice = file.and_then(|path| notice(path, &problems));
    if notice.is_some() {
        // The file's problems, never its content: the counts only.
        tracing::info!(problems = problems.len(), "the keymap file has problems");
    }
    cx.set_global(KeymapState { file: file.map(Path::to_path_buf), notice });
}

/// Reads the keymap file [`install`] read last again and binds everything anew. Returns the
/// notice for the window: the file's problems, or that the keys were reloaded.
pub fn reload(cx: &mut App) -> String {
    let file = cx.try_global::<KeymapState>().and_then(|state| state.file.clone());
    install(cx, file.as_deref());
    match (take_notice(cx), file) {
        (Some(notice), _) => notice,
        (None, Some(file)) => {
            format!("Key bindings reloaded from {}.", display_line(&file.display().to_string(), 80))
        }
        (None, None) => "The default key bindings apply: there is no keymap file.".to_owned(),
    }
}

/// The notice about the keymap file that [`install`] left, once.
pub fn take_notice(cx: &mut App) -> Option<String> {
    if !cx.has_global::<KeymapState>() {
        return None;
    }
    cx.global_mut::<KeymapState>().notice.take()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known(name: &str) -> bool {
        ["workbench::SplitRight", "workbench::ClosePane", "palette::Toggle"].contains(&name)
    }

    fn read(text: &str, platform: &str) -> (UserKeymap, Vec<String>) {
        parse(text, platform, &known)
    }

    #[test]
    fn a_file_gives_commands_keys_in_place_of_their_defaults() {
        let text = r#"
            [bindings]
            "workbench::SplitRight" = "ctrl-alt-d"
            "palette::Toggle" = ["ctrl-shift-p", "f1"]
            "workbench::ClosePane" = []
        "#;
        let (keymap, problems) = read(text, "windows");
        assert_eq!(problems, Vec::<String>::new());
        assert_eq!(keymap.keys("workbench::SplitRight"), Some(&["ctrl-alt-d".to_owned()][..]));
        assert_eq!(keymap.keys("palette::Toggle").map(<[String]>::len), Some(2));
        assert_eq!(keymap.keys("workbench::ClosePane"), Some(&[][..]));
        assert_eq!(keymap.keys("workbench::SplitDown"), None);
    }

    #[test]
    fn the_platform_section_applies_on_its_platform_only() {
        let text = r#"
            [bindings]
            "workbench::SplitRight" = "ctrl-alt-d"
            [platform.macos.bindings]
            "workbench::SplitRight" = "cmd-d"
            [platform.linux.bindings]
            "workbench::ClosePane" = "ctrl-alt-w"
        "#;
        let (mac, problems) = read(text, "macos");
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(mac.keys("workbench::SplitRight"), Some(&["cmd-d".to_owned()][..]));
        assert_eq!(mac.keys("workbench::ClosePane"), None);
        let (windows, _) = read(text, "windows");
        assert_eq!(windows.keys("workbench::SplitRight"), Some(&["ctrl-alt-d".to_owned()][..]));
        assert_eq!(windows.keys("workbench::ClosePane"), None);
    }

    /// A bad entry is left out and named; the rest applies.
    #[test]
    fn bad_entries_are_left_out_and_reported() {
        let text = r#"
            [bindings]
            "workbench::NoSuchThing" = "ctrl-q"
            "workbench::SplitRight" = 3
            "workbench::ClosePane" = ["ctrl-", "ctrl-alt-w"]
            "palette::Toggle" = "f1"
            [colors]
            x = 1
            [platform.amiga.bindings]
            "palette::Toggle" = "f2"
        "#;
        let (keymap, problems) = read(text, "windows");
        assert_eq!(keymap.keys("palette::Toggle"), Some(&["f1".to_owned()][..]));
        assert_eq!(keymap.keys("workbench::ClosePane"), Some(&["ctrl-alt-w".to_owned()][..]));
        assert_eq!(keymap.keys("workbench::SplitRight"), None);
        assert_eq!(problems.len(), 5, "{problems:#?}");
        let all = problems.join("\n");
        for needle in [
            "\u{201c}workbench::NoSuchThing\u{201d} is not a command",
            "\u{201c}workbench::SplitRight\u{201d} needs a key or a list of keys",
            "\u{201c}ctrl-\u{201d} for workbench::ClosePane is not a key",
            "[colors]: not a section",
            "[platform.amiga]: not a platform",
        ] {
            assert!(all.contains(needle), "{needle} in {all}");
        }
    }

    #[test]
    fn a_file_that_is_not_toml_changes_nothing_and_says_where() {
        let (keymap, problems) = read("[bindings]\n\"palette::Toggle\" = \n", "windows");
        assert_eq!(keymap, UserKeymap::default());
        assert_eq!(problems.len(), 1);
        assert!(problems[0].starts_with("line "), "{problems:?}");
    }

    #[test]
    fn the_notice_names_a_few_problems_and_counts_the_rest() {
        let path = Path::new("keymap.toml");
        assert_eq!(notice(path, &[]), None);
        let problems: Vec<String> = (1..=5).map(|i| format!("problem {i}")).collect();
        let text = notice(path, &problems).unwrap();
        assert!(text.contains("problem 1; problem 2; problem 3; and 2 more."), "{text}");
        assert!(!text.contains("problem 4"));
    }

    #[test]
    fn a_missing_file_is_no_problem_and_a_huge_one_is() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(&dir.path().join(FILE_NAME)), Loaded::default());
        let huge = dir.path().join("huge.toml");
        std::fs::write(&huge, vec![b'#'; MAX_FILE_BYTES as usize + 1]).unwrap();
        let loaded = load(&huge);
        assert_eq!(loaded.keymap, UserKeymap::default());
        assert_eq!(loaded.problems.len(), 1);
    }

    /// Names from outside the program are shown bounded and without control characters.
    #[test]
    fn untrusted_names_are_shown_bounded() {
        let text = format!("[bindings]\n\"x\\u001b[2J{}\" = \"f1\"\n", "y".repeat(500));
        let (_, problems) = read(&text, "windows");
        assert_eq!(problems.len(), 1);
        assert!(!problems[0].contains('\u{1b}'), "{problems:?}");
        assert!(problems[0].chars().count() < 120, "{problems:?}");
    }
}

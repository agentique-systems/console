//! Links in a program's output (spec §12.2 "Links", §13.4, §18 Scenario Q): what a Ctrl+click
//! (Cmd+click on macOS) on an output row opens. Nothing opens without that click.
//!
//! * **Which link.** The OSC 8 hyperlink at the clicked column, or else a `file:`, `http:`, or
//!   `https:` URI written as plain text there: the word around the column (up to whitespace),
//!   without punctuation that closes a sentence or a bracket after it, at most
//!   [`MAX_LINK_URI_BYTES`].
//! * **Where it opens** ([`link_click`]). A `file:` link of a WSL2 kernel names a file in its
//!   distribution: the daemon resolves it there (`resolve_link`, the kernel's agent with
//!   `wslpath` rules; spec §13.4: "OSC 7 and OSC 8 `file://` URIs from WSL2 kernels are resolved
//!   inside that distribution"), and it opens at its `\\wsl.localhost\<distro>\…` location. Any
//!   other link goes the way of a link in a Markdown item of the same kernel
//!   (`crate::markdown::output_link_action`): `http`, `https`, `mailto`, and a host kernel's local
//!   `file` link open at once, other schemes ask, script and data targets never open.
//! * **What never opens** ([`resolved_target`]). The resolved file is checked as a host
//!   kernel's `file:` link is (`crate::markdown::local_file_refusal`): never a shortcut
//!   (`.lnk`, `.url`), which may lead anywhere, and never a file on a network drive (a
//!   distribution's `/mnt/z` is the Windows drive `Z:`), with the same notice.

use std::path::PathBuf;

use console_domain::env::{EnvPath, ExecEnv};
use console_domain::limits::MAX_LINK_URI_BYTES;
use console_protocol::client::ResolvedLink;
use console_text::{Line, RowSpan, clusters};

/// The link at cell column `col` (from 0) of the row `span` of `line`, if there is one.
#[must_use]
pub fn link_at(line: &Line, span: &RowSpan, col: u32) -> Option<String> {
    let row = line.row(span);
    let at = byte_at_column(row.text, col)?;
    if let Some(link) = row.links.iter().find(|link| link.bytes.contains(&at)) {
        return Some(link.uri.to_owned());
    }
    uri_around(line.text(), span.bytes.start + at)
}

/// The byte offset of the cluster that covers cell column `col` of `text`; `None` past its end.
fn byte_at_column(text: &str, col: u32) -> Option<usize> {
    let mut cells = 0u32;
    for cluster in clusters(text) {
        cells += u32::from(cluster.cells);
        if col < cells {
            return Some(cluster.bytes.start);
        }
    }
    None
}

/// The URI written as plain text around byte `at` of `text`: the word around it, when it starts
/// with `file:`, `http:`, or `https:`, without the punctuation that ends a sentence or closes a
/// bracket or a quote after it.
fn uri_around(text: &str, at: usize) -> Option<String> {
    if at >= text.len() || !text.is_char_boundary(at) {
        return None;
    }
    let start = text[..at]
        .rfind(char::is_whitespace)
        .map_or(0, |space| space + text[space..].chars().next().map_or(1, char::len_utf8));
    let end = text[at..].find(char::is_whitespace).map_or(text.len(), |space| at + space);
    let token = &text[start..end];
    let front = token.trim_start_matches(['(', '[', '{', '<', '\'', '"']);
    let begin = start + (token.len() - front.len());
    let word =
        front.trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '}', '>', '\'', '"']);
    let scheme = word.split_once(':').map(|(scheme, _)| scheme.to_ascii_lowercase());
    let linked = matches!(scheme.as_deref(), Some("file" | "http" | "https"));
    let inside = (begin..begin + word.len()).contains(&at);
    (linked && inside && word.len() <= MAX_LINK_URI_BYTES).then(|| word.to_owned())
}

/// What a click on a link of a kernel in `env` does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkClick {
    /// A `file:` link of a WSL2 kernel: ask the daemon which file it names
    /// (`resolve_link`), then open that.
    Resolve(String),
    /// Any other link: as a Markdown item's link of the same kernel.
    Open(String),
}

/// What a click on `target`, printed by a kernel in `env`, does (module documentation).
#[must_use]
pub fn link_click(target: String, env: &ExecEnv) -> LinkClick {
    let file =
        target.split_once(':').is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("file"));
    match env {
        ExecEnv::Wsl { .. } if file => LinkClick::Resolve(target),
        _ => LinkClick::Open(target),
    }
}

/// Where a resolved link opens: its file on this machine, unless the rule every file link
/// Console opens follows refuses it (`crate::markdown::local_file_refusal`, with `network`
/// for this machine's drives). A refusal says why, in the words a host kernel's link uses.
pub fn resolved_target(
    link: &ResolvedLink,
    network: impl Fn(char) -> bool,
) -> Result<PathBuf, &'static str> {
    let EnvPath::Host(path) = &link.host_path else {
        return Err("The link names no file of this machine.");
    };
    match crate::markdown::local_file_refusal(&path.to_string_lossy(), network) {
        Some(why) => Err(why),
        None => Ok(path.clone()),
    }
}

#[cfg(test)]
mod tests {
    use console_domain::output::{LogicalLine, StyledText};

    use super::*;

    fn line(text: &str) -> Line {
        let segment = LogicalLine::segment(StyledText::plain(text).unwrap(), 0, false);
        Line::from_segments([&segment])
    }

    fn at(text: &str, col: u32) -> Option<String> {
        let line = line(text);
        let span = line.wrap(400).remove(0);
        link_at(&line, &span, col)
    }

    #[test]
    fn a_plain_file_uri_is_found_around_the_column() {
        let text = "see file:///home/dev/notes.txt.";
        assert_eq!(at(text, 4).as_deref(), Some("file:///home/dev/notes.txt"));
        assert_eq!(at(text, 30).as_deref(), None, "the full stop after it is not the link");
        assert_eq!(at(text, 0), None, "not on the link");
        assert_eq!(at(text, 200), None, "past the end");
        assert_eq!(at("(https://example.com/a)", 3).as_deref(), Some("https://example.com/a"));
        assert_eq!(at("javascript:alert(1)", 2), None, "only file, http, https as text");
        assert_eq!(at("FILE:///C:/x", 1).as_deref(), Some("FILE:///C:/x"));
    }

    #[test]
    fn columns_count_cells_not_bytes() {
        // Two wide characters take four cells before the link.
        assert_eq!(at("漢字 file:///a", 5).as_deref(), Some("file:///a"));
        assert_eq!(at("漢字 file:///a", 1), None);
    }

    #[test]
    fn an_osc8_hyperlink_wins_over_the_text() {
        let text = StyledText::new(
            "open here".into(),
            Vec::new(),
            vec![console_domain::output::Link {
                start: 5,
                len: 4,
                uri: "file:///home/dev/x.txt".into(),
            }],
        )
        .unwrap();
        let segment = LogicalLine::segment(text, 0, false);
        let line = Line::from_segments([&segment]);
        let span = line.wrap(80).remove(0);
        assert_eq!(link_at(&line, &span, 6).as_deref(), Some("file:///home/dev/x.txt"));
        assert_eq!(link_at(&line, &span, 1), None);
    }

    #[test]
    fn a_wsl_kernels_file_link_is_resolved_in_its_distribution() {
        let ubuntu = ExecEnv::Wsl { distro: "Ubuntu".into() };
        let file = "file:///home/dev/notes.txt".to_owned();
        assert_eq!(link_click(file.clone(), &ubuntu), LinkClick::Resolve(file.clone()));
        assert_eq!(link_click(file.clone(), &ExecEnv::Host), LinkClick::Open(file));
        let web = "https://example.com".to_owned();
        assert_eq!(link_click(web.clone(), &ubuntu), LinkClick::Open(web));
    }

    /// Security review (M3-14): a WSL2 kernel's resolved link meets the rule of a host
    /// kernel's `file:` link: no shortcut, no network drive, with the same notice.
    #[test]
    fn a_resolved_shortcut_or_network_file_does_not_open() {
        let resolved = |path: &str, host: &str| ResolvedLink {
            path: EnvPath::Wsl { distro: "Ubuntu".into(), path: path.into() },
            host_path: EnvPath::Host(host.into()),
        };
        let drive_z = |letter: char| letter.eq_ignore_ascii_case(&'z');
        let notes = resolved("/home/dev/notes.txt", r"\\wsl.localhost\Ubuntu\home\dev\notes.txt");
        assert_eq!(
            resolved_target(&notes, drive_z),
            Ok(PathBuf::from(r"\\wsl.localhost\Ubuntu\home\dev\notes.txt"))
        );
        let shortcut = "A file link to a shortcut does not open.";
        for (path, host) in [
            ("/home/dev/docs/x.url", r"\\wsl.localhost\Ubuntu\home\dev\docs\x.url"),
            ("/home/dev/app.lnk", r"\\wsl.localhost\Ubuntu\home\dev\app.lnk"),
            ("/home/dev/APP.LNK.", r"\\wsl.localhost\Ubuntu\home\dev\APP.LNK."),
            ("/mnt/c/Users/me/Desktop/a.lnk", r"C:\Users\me\Desktop\a.lnk"),
        ] {
            assert_eq!(resolved_target(&resolved(path, host), drive_z), Err(shortcut), "{host}");
        }
        // `/mnt/z` is the mapped network drive `Z:`, which `wslpath -w` gives back.
        let network = resolved("/mnt/z/share/p.exe", r"Z:\share\p.exe");
        assert_eq!(
            resolved_target(&network, drive_z),
            Err("A file link to another computer does not open.")
        );
        let local = resolved("/mnt/c/src/app/file.txt", r"C:\src\app\file.txt");
        assert_eq!(resolved_target(&local, drive_z), Ok(PathBuf::from(r"C:\src\app\file.txt")));
        // A host kernel's link to the same places is refused alike.
        assert_eq!(
            crate::markdown::local_file_refusal(r"Z:\share\p.exe", drive_z),
            Some("A file link to another computer does not open.")
        );
    }

    #[test]
    fn a_huge_word_is_no_link() {
        let long = format!("file:///{}", "a".repeat(MAX_LINK_URI_BYTES));
        assert_eq!(at(&long, 3), None);
    }
}

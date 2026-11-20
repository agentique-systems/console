//! Program-controlled text from the terminal stream (spec §5.6, §12.1, §12.2;
//! `docs/protocols/host.md` "Program-controlled text"): the title of a live cell (OSC 0, OSC 2)
//! and the working directory a program reports (OSC 7, OSC 9;9).
//!
//! Everything here comes from the programs in the session and is untrusted. A title is
//! sanitized (control characters removed, at most 1,024 characters,
//! [`console_domain::limits::sanitize_title`]); a directory that is not a valid absolute path of
//! this machine ([`EnvPath::validate`]) is dropped and stays unknown. Both are for display only
//! (spec §4.10): neither ever changes the kernel's own working directory, which the kernel
//! reports over its channel, and neither can trigger anything (spec §4.9, §12.2).

use std::path::PathBuf;

use console_domain::env::EnvPath;
use console_domain::limits::sanitize_title;

/// The OSC numbers the session engine takes out of the stream besides the ones its scanner
/// always takes (OSC 7, OSC 133, the Console-private OSC 7711, APC): titles (0, 2) and the
/// `9;9` working directory of Windows programs (9).
pub const EXTRA_OSC: &[u32] = &[0, 2, 9];

/// What an intercepted OSC reports that Console shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Report {
    /// The live cell's title (OSC 0, OSC 2), sanitized.
    Title(String),
    /// The working directory a program reported (OSC 7, OSC 9;9), validated.
    Cwd(EnvPath),
}

/// The report of `OSC number ; payload`, if the sequence is one Console shows and its content
/// is valid. `payload` is the text after `number;` (the scanner has already removed control
/// characters and replaced invalid UTF-8).
#[must_use]
pub fn report(number: u32, payload: &str) -> Option<Report> {
    match number {
        0 | 2 => Some(Report::Title(sanitize_title(payload))),
        7 => osc7_cwd(payload).map(Report::Cwd),
        9 => payload.strip_prefix("9;").and_then(osc9_cwd).map(Report::Cwd),
        _ => None,
    }
}

/// The directory of an OSC 7 report, `file://<host>/<path>` with a percent-encoded path. The
/// host part is not checked: the report is for display only (spec §4.10). A Windows path
/// arrives as `file:///C:/dir`, whose leading slash is dropped.
#[must_use]
pub fn osc7_cwd(uri: &str) -> Option<EnvPath> {
    let scheme = uri.get(..7)?;
    if !scheme.eq_ignore_ascii_case("file://") {
        return None;
    }
    let rest = &uri[7..];
    let path = &rest[rest.find('/')?..];
    let bytes = percent_decode(path)?;
    let mut text = String::from_utf8(bytes).ok()?;
    let drive = text.as_bytes();
    if drive.len() >= 3 && drive[0] == b'/' && drive[1].is_ascii_alphabetic() && drive[2] == b':' {
        text.remove(0);
    }
    host_path(text)
}

/// The directory of an OSC 9;9 report (ConEmu's form, which Windows programs use): the path,
/// optionally in double quotes.
#[must_use]
pub fn osc9_cwd(text: &str) -> Option<EnvPath> {
    let unquoted = text.strip_prefix('"').and_then(|t| t.strip_suffix('"')).unwrap_or(text);
    host_path(unquoted.to_owned())
}

/// `text` as a path of this machine, if it is absolute here and valid ([`EnvPath::validate`]).
fn host_path(text: String) -> Option<EnvPath> {
    let path = PathBuf::from(text);
    if !path.is_absolute() {
        return None;
    }
    let path = EnvPath::Host(path);
    path.validate().ok().map(|()| path)
}

/// `%XX` escapes decoded; `None` for a malformed escape.
fn percent_decode(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' {
            let hex = std::str::from_utf8(bytes.get(at + 1..at + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A path that is absolute on the machine the test runs on.
    fn absolute(posix: &str, windows: &str) -> &'static str {
        let text = if std::env::consts::OS == "windows" { windows } else { posix };
        Box::leak(text.to_owned().into_boxed_str())
    }

    #[test]
    fn titles_are_sanitized_and_bounded() {
        assert_eq!(report(0, "vim notes"), Some(Report::Title("vim notes".into())));
        assert_eq!(report(2, "a\u{9b}b"), Some(Report::Title("ab".into())));
        let Some(Report::Title(long)) = report(2, &"é".repeat(5000)) else { panic!() };
        assert_eq!(long.chars().count(), console_domain::limits::MAX_TITLE_CHARS);
    }

    #[test]
    fn osc7_reports_a_percent_encoded_absolute_path() {
        if std::env::consts::OS == "windows" {
            assert_eq!(
                report(7, "file://host/C:/Users/u/caf%C3%A9%20x"),
                Some(Report::Cwd(EnvPath::Host("C:/Users/u/café x".into())))
            );
            assert_eq!(report(7, "file:///home/u"), None, "not absolute on Windows");
        } else {
            assert_eq!(
                report(7, "file://host/home/u/caf%C3%A9%20x"),
                Some(Report::Cwd(EnvPath::Host("/home/u/café x".into())))
            );
            assert_eq!(report(7, "FILE:///tmp"), Some(Report::Cwd(EnvPath::Host("/tmp".into()))));
        }
        for bad in [
            "http://host/tmp",
            "file://host",
            "file://host/a%2",
            "file://host/a%zz",
            "file://host/%FF",
            "file:///a%0Ab",
            "file:/",
        ] {
            assert_eq!(report(7, bad), None, "{bad}");
        }
    }

    #[test]
    fn osc9_9_reports_a_path_quoted_or_not() {
        let path = absolute("/srv/app", "C:\\src\\app");
        let expected = Some(Report::Cwd(EnvPath::Host(path.into())));
        assert_eq!(report(9, &format!("9;{path}")), expected);
        assert_eq!(report(9, &format!("9;\"{path}\"")), expected);
        // Other OSC 9 forms (notifications, progress) report nothing.
        assert_eq!(report(9, "4;1;50"), None);
        assert_eq!(report(9, "build done"), None);
        assert_eq!(report(9, "9;relative"), None);
        assert_eq!(report(133, "A"), None);
    }
}

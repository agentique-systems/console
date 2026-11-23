//! Program-controlled text from the terminal stream (spec §5.6, §12.1, §12.2;
//! `docs/protocols/host.md` "Program-controlled text"): the title of a live cell (OSC 0, OSC 2),
//! the working directory a program reports (OSC 7, OSC 9;9), and what a program asks of the
//! clipboard (OSC 52).
//!
//! Everything here comes from the programs in the session and is untrusted. A title is
//! sanitized (control characters removed, at most 1,024 characters,
//! [`console_domain::limits::sanitize_title`]); a directory that is not a valid absolute path of
//! this machine ([`EnvPath::validate`]) is dropped and stays unknown. Both are for display only
//! (spec §4.10): neither ever changes the kernel's own working directory, which the kernel
//! reports over its channel, and neither can trigger anything (spec §4.9, §12.2). A clipboard
//! read is never answered; a clipboard write is decoded and bounded here and goes to the daemon,
//! which decides (spec §12.2, `engine.rs`).

use std::path::PathBuf;

use console_domain::env::EnvPath;
use console_domain::limits::sanitize_title;

/// The OSC numbers the session engine takes out of the stream besides the ones its scanner
/// always takes (OSC 7, OSC 133, the Console-private OSC 7711, APC): titles (0, 2) and the
/// `9;9` working directory of Windows programs (9). [`CLIPBOARD_OSC`] is taken out too, with a
/// limit of its own ([`CLIPBOARD_OSC_LIMIT`]).
pub const EXTRA_OSC: &[u32] = &[0, 2, 9];

/// The clipboard OSC (spec §5.6).
pub const CLIPBOARD_OSC: u32 = 52;

/// Longest OSC 52 payload (selections, `;`, base64 data) the engine takes out of the stream in
/// bytes: spec §12.2's limit for OSC strings, 1 MiB. A longer one is dropped whole by the
/// scanner, and its bytes never reach the emulator.
pub const CLIPBOARD_OSC_LIMIT: usize = 1 << 20;

/// Longest clipboard text a write request carries, in bytes of UTF-8: the protocol's bound
/// ([`console_domain::limits::MAX_CLIPBOARD_BYTES`]). A write whose decoded text is longer is
/// dropped without being decoded: a request then fits one host protocol frame with room to
/// spare.
pub const MAX_CLIPBOARD_TEXT: usize = console_domain::limits::MAX_CLIPBOARD_BYTES;

/// What a program asked of the clipboard with OSC 52 (spec §5.6, §12.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Clipboard {
    /// `OSC 52 ; Pc ; ?`: a read. Denied always; nothing is ever answered.
    Read,
    /// A write, which needs the user's consent.
    Write(ClipboardWrite),
}

/// A clipboard write a program asked for (OSC 52), decoded and bounded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardWrite {
    /// The program named the clipboard (`c`, or `s`, or no selection at all).
    pub clipboard: bool,
    /// The program named the primary selection (`p`), which only X11 and Wayland have.
    pub primary: bool,
    /// The text: the base64 data decoded (UTF-8), control characters other than tab, line feed,
    /// and carriage return removed (spec §12.2 "Paste"); at most [`MAX_CLIPBOARD_TEXT`] bytes.
    /// Empty clears the selections named.
    pub text: String,
}

/// The clipboard request of `OSC 52 ; payload`, or `None` when it is malformed, names no
/// selection Console has (only the secondary selection or cut buffers), decodes to something
/// other than UTF-8 text, or is longer than [`MAX_CLIPBOARD_TEXT`] once decoded. `payload` is
/// the text after `52;`.
#[must_use]
pub fn clipboard(payload: &str) -> Option<Clipboard> {
    let (selections, data) = payload.split_once(';')?;
    // No selection means `s 0`: the selection, which Console holds in the clipboard.
    let mut write =
        ClipboardWrite { clipboard: selections.is_empty(), primary: false, text: String::new() };
    for selection in selections.chars() {
        match selection {
            'c' | 's' => write.clipboard = true,
            'p' => write.primary = true,
            'q' | '0'..='7' => {}
            _ => return None,
        }
    }
    if !write.clipboard && !write.primary {
        return None;
    }
    if data == "?" {
        return Some(Clipboard::Read);
    }
    // The decoded length is known before decoding; nothing longer than the limit is decoded,
    // and the text is the decoded bytes themselves, cleaned in place.
    if data.trim_end_matches('=').len() / 4 * 3 > MAX_CLIPBOARD_TEXT {
        return None;
    }
    let mut text = String::from_utf8(decode_base64(data)?).ok()?;
    text.retain(|c| !c.is_control() || matches!(c, '\t' | '\n' | '\r'));
    (text.len() <= MAX_CLIPBOARD_TEXT).then(|| {
        write.text = text;
        Clipboard::Write(write)
    })
}

/// Standard base64 (RFC 4648 §4), padding optional, nothing else allowed; `None` otherwise.
fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let data = text.trim_end_matches('=');
    if text.len() - data.len() > 2 || data.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(data.len() / 4 * 3 + 2);
    let (mut word, mut bits) = (0u32, 0u32);
    for byte in data.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        word = (word << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            // The top bits of `word` above `bits + 8` are always zero here.
            out.push((word >> bits) as u8);
            word &= (1 << bits) - 1;
        }
    }
    Some(out)
}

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
    osc7_text(uri).and_then(host_path)
}

/// The decoded path of an OSC 7 report (see [`osc7_cwd`]), not yet placed in an execution
/// environment: a WSL2 kernel's is a path of its distribution (`Engine::kernel_path`).
#[must_use]
pub fn osc7_text(uri: &str) -> Option<String> {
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
    Some(text)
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
        assert_eq!(report(52, "c;aGVsbG8="), None, "the clipboard is no report");
    }

    fn write(clipboard: bool, primary: bool, text: &str) -> Option<Clipboard> {
        Some(Clipboard::Write(ClipboardWrite { clipboard, primary, text: text.to_owned() }))
    }

    #[test]
    fn clipboard_writes_are_decoded() {
        assert_eq!(clipboard("c;aGVsbG8="), write(true, false, "hello"));
        assert_eq!(clipboard("c;aGVsbG8"), write(true, false, "hello"), "padding is optional");
        assert_eq!(clipboard(";aGk="), write(true, false, "hi"), "no selection: the clipboard");
        assert_eq!(clipboard("s0;aGk="), write(true, false, "hi"));
        assert_eq!(clipboard("p;aGk="), write(false, true, "hi"));
        assert_eq!(clipboard("pc;aGk="), write(true, true, "hi"));
        assert_eq!(clipboard("c;"), write(true, false, ""), "empty data clears");
        // RFC 4648 §10.
        for (encoded, plain) in [
            ("", ""),
            ("Zg==", "f"),
            ("Zm8=", "fo"),
            ("Zm9v", "foo"),
            ("Zm9vYg==", "foob"),
            ("Zm9vYmE=", "fooba"),
            ("Zm9vYmFy", "foobar"),
        ] {
            assert_eq!(clipboard(&format!("c;{encoded}")), write(true, false, plain), "{encoded}");
        }
        // UTF-8, and the digits `+` and `/`.
        assert_eq!(clipboard("c;w6nml6U="), write(true, false, "é日"));
        assert_eq!(clipboard("c;Pz8/fn5+"), write(true, false, "???~~~"));
        assert_eq!(clipboard("c;+/8="), None, "0xFB 0xFF is not UTF-8");
    }

    #[test]
    fn clipboard_text_keeps_tabs_and_line_breaks_only() {
        // "a\tb\r\nc\x1b[201~d\x07e\u{9b}f"
        let encoded = "YQliDQpjG1syMDF+ZAdlwptm";
        assert_eq!(clipboard(&format!("c;{encoded}")), write(true, false, "a\tb\r\nc[201~def"));
    }

    #[test]
    fn clipboard_reads_and_bad_requests() {
        assert_eq!(clipboard("c;?"), Some(Clipboard::Read));
        assert_eq!(clipboard(";?"), Some(Clipboard::Read));
        assert_eq!(clipboard("p;?"), Some(Clipboard::Read));
        for bad in [
            "c",
            "x;aGk=",
            "C;aGk=",
            "q;aGk=",
            "07;aGk=",
            "q;?",
            "c;a",
            "c;aGk===",
            "c;a=Gk",
            "c;aGk\u{fffd}",
            "c;aG k=",
            "c;??",
        ] {
            assert_eq!(clipboard(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn clipboard_writes_are_bounded() {
        // "QUFB" is "AAA".
        let at_limit = "QUFB".repeat(MAX_CLIPBOARD_TEXT / 3);
        let Some(Clipboard::Write(write)) = clipboard(&format!("c;{at_limit}")) else { panic!() };
        assert_eq!(write.text.len(), MAX_CLIPBOARD_TEXT);
        let over = "QUFB".repeat(MAX_CLIPBOARD_TEXT / 3 + 1);
        assert_eq!(clipboard(&format!("c;{over}")), None);
        // Within the limit, but not text ("////" is three 0xFF bytes).
        let invalid = "////".repeat(1000);
        assert_eq!(clipboard(&format!("c;{invalid}")), None);
    }
}

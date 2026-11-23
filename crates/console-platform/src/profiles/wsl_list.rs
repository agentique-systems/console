//! What `wsl.exe --list --verbose` prints (spec §6.10 "Discovery": installed distributions
//! through `wsl.exe --list --verbose`, with the per-user Lxss registry key as fallback).
//!
//! ```text
//!   NAME            STATE           VERSION
//! * Ubuntu          Running         2
//!   docker-desktop  Stopped         2
//! ```
//!
//! `wsl.exe` writes UTF-16LE to a pipe (with or without a byte-order mark), and UTF-8 when
//! `WSL_UTF8=1` is set; both are read. The header and the state are localized, so neither is
//! interpreted: a line is a distribution when it has a name, at least one word of state, and a
//! decimal version as its last word, optionally after `*`, which marks the default. A stopped
//! VM lists its distributions as stopped, without starting. Anything else (the header, the
//! message of a machine without distributions, a format this code does not know) is skipped;
//! output with no distribution in it is not a listing, so detection falls back to the registry.
//!
//! Pure; the process is started by the platform's [`super::SystemView`].

/// Most bytes of `wsl.exe`'s output read.
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// What running `wsl.exe --list --verbose` gave ([`super::SystemView::wsl_list`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WslListing {
    /// Not run: no WSL on this platform, or nothing registered that it could list.
    NotRun,
    /// It exited with status 0 and printed this (at most [`MAX_OUTPUT_BYTES`]).
    Output(Vec<u8>),
    /// It could not be started or exited with another status: a short reason.
    Failed(String),
    /// It did not exit within its time and was ended.
    TimedOut,
}

/// One distribution in the listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    /// Its name, as printed (checked by the caller).
    pub name: String,
    /// Its WSL version (1 or 2; anything else is unknown).
    pub version: u32,
    /// Marked `*`: the default distribution.
    pub is_default: bool,
}

/// The distributions in `output`; `None` when it lists none (see the module documentation).
#[must_use]
pub fn parse(output: &[u8]) -> Option<Vec<Listed>> {
    let text = decode(&output[..output.len().min(MAX_OUTPUT_BYTES)]);
    let listed: Vec<Listed> = text.lines().filter_map(parse_line).collect();
    (!listed.is_empty()).then_some(listed)
}

/// UTF-16LE when the output starts with its byte-order mark or has NUL as every second byte
/// of its first characters (ASCII text in UTF-16LE); UTF-8 otherwise. Invalid sequences become
/// U+FFFD, and NUL characters are dropped.
fn decode(bytes: &[u8]) -> String {
    let bom = bytes.starts_with(&[0xFF, 0xFE]);
    let head = &bytes[..bytes.len().min(64)];
    let odd_nuls = head.iter().skip(1).step_by(2).filter(|byte| **byte == 0).count();
    let utf16 = bom || (head.len() >= 4 && odd_nuls * 2 >= head.len() / 2);
    let text = if utf16 {
        let body = if bom { &bytes[2..] } else { bytes };
        let units: Vec<u16> =
            body.chunks_exact(2).map(|pair| u16::from_le_bytes([pair[0], pair[1]])).collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    };
    text.replace('\0', "")
}

/// A line that names a distribution: `[*] <name> <state…> <version>`.
fn parse_line(line: &str) -> Option<Listed> {
    let mut words: Vec<&str> = line.split_whitespace().collect();
    let is_default = match words.first() {
        Some(&"*") => {
            words.remove(0);
            true
        }
        Some(first) if first.len() > 1 && first.starts_with('*') => {
            words[0] = &words[0][1..];
            true
        }
        _ => false,
    };
    if words.len() < 3 {
        return None;
    }
    let version = words.last()?;
    if version.is_empty() || version.len() > 3 || !version.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(Listed { name: words[0].to_owned(), version: version.parse().ok()?, is_default })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16(text: &str, bom: bool) -> Vec<u8> {
        let mut bytes = if bom { vec![0xFF, 0xFE] } else { Vec::new() };
        bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        bytes
    }

    /// Recorded on Windows 11 24H2, WSL 2.4 (UTF-16LE through a pipe, no byte-order mark).
    const RUNNING: &str = "  NAME              STATE           VERSION\r\n\
                           * Ubuntu            Running         2\r\n  \
                           docker-desktop    Stopped         2\r\n  \
                           Legacy            Stopped         1\r\n";

    #[test]
    fn utf16_output_with_and_without_a_byte_order_mark_is_read() {
        for bom in [false, true] {
            let listed = parse(&utf16(RUNNING, bom)).expect("a listing");
            assert_eq!(
                listed,
                [
                    Listed { name: "Ubuntu".into(), version: 2, is_default: true },
                    Listed { name: "docker-desktop".into(), version: 2, is_default: false },
                    Listed { name: "Legacy".into(), version: 1, is_default: false },
                ]
            );
        }
    }

    #[test]
    fn utf8_output_is_read_too() {
        // `WSL_UTF8=1`.
        let listed = parse(RUNNING.as_bytes()).expect("a listing");
        assert_eq!(listed.len(), 3);
        assert!(listed[0].is_default);
    }

    #[test]
    fn a_stopped_vm_lists_its_distributions_as_stopped() {
        let stopped = "  NAME      STATE           VERSION\r\n* Ubuntu    Stopped         2\r\n";
        let listed = parse(&utf16(stopped, false)).expect("a listing");
        assert_eq!(listed, [Listed { name: "Ubuntu".into(), version: 2, is_default: true }]);
    }

    #[test]
    fn localized_headers_and_states_are_not_interpreted() {
        // German: the header and the state are translated, the state has two words.
        let german = "  NAME      STATUS            VERSION\r\n* Ubuntu    Wird ausgeführt   2\r\n";
        let listed = parse(&utf16(german, true)).expect("a listing");
        assert_eq!(listed, [Listed { name: "Ubuntu".into(), version: 2, is_default: true }]);
    }

    #[test]
    fn an_empty_list_or_unknown_output_is_no_listing() {
        // What `wsl.exe` prints on a machine without distributions (it also exits non-zero).
        let none = "Windows Subsystem for Linux has no installed distributions.\r\n\
                    Use 'wsl.exe --list --online' to list available distributions\r\n\
                    and 'wsl.exe --install <Distro>' to install.\r\n";
        assert_eq!(parse(&utf16(none, false)), None);
        assert_eq!(parse(b""), None);
        assert_eq!(parse(b"\xFF\xFE"), None);
        assert_eq!(parse(&utf16("  NAME   STATE   VERSION\r\n", false)), None);
        assert_eq!(parse(&[0xFF; 300]), None);
    }

    #[test]
    fn odd_lines_never_panic_and_bounds_hold() {
        for line in ["*", "* ", "*Ubuntu Running 2", "x y 99999", "a b c", "\u{202e} x 2"] {
            let _ = parse(line.as_bytes());
        }
        assert_eq!(
            parse_line("*Ubuntu Running 2"),
            Some(Listed { name: "Ubuntu".into(), version: 2, is_default: true })
        );
        assert_eq!(parse_line("x y 99999"), None, "a version is a small number");
        let huge = "  Ubuntu Running 2\r\n".repeat(10_000);
        assert!(parse(huge.as_bytes()).is_some_and(|listed| listed.len() <= MAX_OUTPUT_BYTES));
    }
}

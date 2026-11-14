//! Resolution of `file://` URIs reported by a session through OSC 7 and OSC 8 (spec §11.3).
//!
//! A URI is resolved **in the environment of the session that printed it**, never by looking
//! at its text alone. WSL gives a distribution the Windows computer name as its hostname by
//! default, so `file://PC/home/u` printed by a WSL2 session and by a host session look the
//! same; the session decides (spec §11.3: URIs from WSL2 sessions resolve "as paths inside that
//! distro, not as host paths").
//!
//! Rules, all strict (the URI is PTY output, which is untrusted — spec §13.1):
//!
//! - The host part must be empty, `localhost`, or the known hostname of the session's
//!   environment (compared without ASCII case). **Any other host is an error**
//!   ([`PathError::ForeignHost`]), not an "unverified" result: such a URI usually comes from a
//!   remote shell (SSH), and its path would name an unrelated local file. When the hostname of
//!   the environment is not known, only the empty host and `localhost` are accepted. On Windows
//!   this also means `file://server/share/x` is never turned into `\\server\share\x`.
//! - Percent escapes are decoded; the result must be UTF-8. A lone `%` is an error. A decoded
//!   path that contains a control character (NUL, the C0 set including line feed and escape,
//!   DEL, the C1 set) is an error in every environment ([`PathError::InvalidCharacter`]).
//!   Characters that should have been escaped but were not (spaces, non-ASCII) are taken
//!   literally, because several shells' OSC 7 hooks do not escape.
//! - A query or a fragment is an error ([`PathError::UriQueryOrFragment`]).
//! - On a Windows host the path must be a drive path (`file:///C:/src`); the result is
//!   normalised (`C:\src`). An MSYS-style `/c/src` is refused, not guessed.
//! - In a WSL2 or POSIX session the path is kept exactly as reported.

use std::path::PathBuf;

use console_domain::{EnvPath, ExecEnv};

use crate::distro::validate_distro_name;
use crate::path::{PathError, WindowsPath, parse_windows};

/// The path syntax of the machine the daemon runs on, for sessions in `ExecEnv::Host`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostPathStyle {
    /// Drive letters and backslashes.
    Windows,
    /// A single root and forward slashes (Linux, macOS).
    Posix,
}

impl HostPathStyle {
    /// The style of the platform this crate was built for. This is the one place in the path
    /// logic that depends on the target; everything else takes the style as a parameter.
    pub const NATIVE: Self = if cfg!(windows) { Self::Windows } else { Self::Posix };
}

/// Resolves an OSC 7 / OSC 8 `file://host/path` URI reported by a session running in `env`
/// (spec §11.3), using the host path syntax of this platform.
///
/// `hostname` is the hostname of the session's environment when it is known: the machine's
/// name for `ExecEnv::Host`, the distribution's hostname (reported by the session host) for
/// `ExecEnv::Wsl`. See the module documentation for the rules.
pub fn resolve_file_uri(
    uri: &str,
    env: &ExecEnv,
    hostname: Option<&str>,
) -> Result<EnvPath, PathError> {
    resolve_file_uri_as(uri, env, hostname, HostPathStyle::NATIVE)
}

/// [`resolve_file_uri`] with an explicit host path style, so the logic can be exercised for
/// every platform on any host.
pub fn resolve_file_uri_as(
    uri: &str,
    env: &ExecEnv,
    hostname: Option<&str>,
    style: HostPathStyle,
) -> Result<EnvPath, PathError> {
    let (scheme, rest) = uri.split_once(':').ok_or(PathError::NotFileUri)?;
    if !scheme.eq_ignore_ascii_case("file") {
        return Err(PathError::NotFileUri);
    }
    // `file://host/path`, `file:///path`, or `file:/path` (RFC 8089).
    let (host, raw_path) = match rest.strip_prefix("//") {
        Some(after) => {
            let end = after.find('/').ok_or(PathError::NotFileUri)?;
            after.split_at(end)
        }
        None if rest.starts_with('/') => ("", rest),
        None => return Err(PathError::NotFileUri),
    };
    if raw_path.contains(['?', '#']) {
        return Err(PathError::UriQueryOrFragment);
    }

    let local = host.is_empty()
        || host.eq_ignore_ascii_case("localhost")
        || hostname.is_some_and(|known| !known.is_empty() && host.eq_ignore_ascii_case(known));
    if !local {
        return Err(PathError::ForeignHost { host: host.to_owned() });
    }

    let path = percent_decode(raw_path)?;
    // The URI is PTY output. A path with a control character (NUL, C0, DEL, C1) is refused for
    // every environment: shown or typed back into a terminal it would act as a control.
    if let Some(ch) = path.chars().find(|ch| ch.is_control()) {
        return Err(PathError::InvalidCharacter { ch });
    }

    match (env, style) {
        (ExecEnv::Wsl { distro }, _) => {
            validate_distro_name(distro)?;
            Ok(EnvPath::Wsl { distro: distro.clone(), path })
        }
        (ExecEnv::Host, HostPathStyle::Posix) => Ok(EnvPath::Host(PathBuf::from(path))),
        (ExecEnv::Host, HostPathStyle::Windows) => {
            // `/C:/src/app`: the drive path follows the leading slash.
            match parse_windows(&path[1..]) {
                Ok(WindowsPath::Drive { letter, components }) => {
                    Ok(EnvPath::Host(PathBuf::from(WindowsPath::drive_text(letter, &components))))
                }
                // `/`, `/c/src` (MSYS), `/home/u`, `//server/share`: not a Windows drive path.
                Ok(WindowsPath::WslShare { .. })
                | Err(PathError::Empty | PathError::Relative { .. } | PathError::UncShare { .. }) => {
                    Err(PathError::Relative { path })
                }
                Err(other) => Err(other),
            }
        }
    }
}

/// Decodes `%XX` escapes. The result must be UTF-8.
fn percent_decode(text: &str) -> Result<String, PathError> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = bytes.get(index + 1).copied().and_then(hex_value);
            let low = bytes.get(index + 2).copied().and_then(hex_value);
            match (high, low) {
                (Some(high), Some(low)) => out.push(high << 4 | low),
                _ => return Err(PathError::BadPercentEncoding),
            }
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).map_err(|_| PathError::NotUnicode)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::path::{DistroMounts, translate};

    fn ubuntu() -> ExecEnv {
        ExecEnv::Wsl { distro: "Ubuntu".into() }
    }

    fn wsl(path: &str) -> EnvPath {
        EnvPath::Wsl { distro: "Ubuntu".into(), path: path.into() }
    }

    fn host(path: &str) -> EnvPath {
        EnvPath::Host(PathBuf::from(path))
    }

    fn windows_host(uri: &str, hostname: Option<&str>) -> Result<EnvPath, PathError> {
        resolve_file_uri_as(uri, &ExecEnv::Host, hostname, HostPathStyle::Windows)
    }

    #[test]
    fn a_windows_host_session_resolves_drive_paths() {
        let table = [
            ("file:///C:/src/app", None, "C:\\src\\app"),
            ("file:///c:/src/app/", None, "C:\\src\\app"),
            ("file:///C:/", None, "C:\\"),
            ("file://localhost/C:/src", None, "C:\\src"),
            ("FILE://LOCALHOST/C:/src", None, "C:\\src"),
            ("file:/C:/src", None, "C:\\src"),
            ("file://DESKTOP-1/C:/src/app", Some("DESKTOP-1"), "C:\\src\\app"),
            ("file://desktop-1/C:/src/app", Some("DESKTOP-1"), "C:\\src\\app"),
            ("file:///C:/Program%20Files/a%20b.txt", None, "C:\\Program Files\\a b.txt"),
            ("file:///C:/Program Files/a b.txt", None, "C:\\Program Files\\a b.txt"),
            ("file:///C:/Users/Zo%C3%AB/%E6%96%87%E6%A1%A3", None, "C:\\Users\\Zoë\\文档"),
            ("file:///C:/Users/Zoë/文档", None, "C:\\Users\\Zoë\\文档"),
            ("file:///C:/100%25/a%2Bb", None, "C:\\100%\\a+b"),
            ("file:///C:%5Csrc%5Capp", None, "C:\\src\\app"),
            ("file:///C:/src/../lib", None, "C:\\lib"),
        ];
        for (uri, hostname, path) in table {
            assert_eq!(windows_host(uri, hostname), Ok(host(path)), "{uri}");
        }
    }

    #[test]
    fn a_windows_host_session_refuses_what_is_not_a_drive_path() {
        for uri in ["file:///c/src/app", "file:///home/u", "file:///", "file:////server/share/x"] {
            assert!(
                matches!(windows_host(uri, None), Err(PathError::Relative { .. })),
                "{uri}: {:?}",
                windows_host(uri, None)
            );
        }
        assert_eq!(
            windows_host("file:///%5C%5C.%5Cpipe%5Cx", None),
            Err(PathError::DevicePath { path: "\\\\.\\pipe\\x".into() })
        );
        assert_eq!(
            windows_host("file:///C:/src/NUL", None),
            Err(PathError::DevicePath { path: "C:/src/NUL".into() })
        );
        assert_eq!(
            windows_host("file:///C:/a%3Ab", None),
            Err(PathError::InvalidCharacter { ch: ':' })
        );
    }

    #[test]
    fn a_posix_host_session_keeps_the_path_as_reported() {
        let resolve = |uri, hostname| {
            resolve_file_uri_as(uri, &ExecEnv::Host, hostname, HostPathStyle::Posix)
        };
        assert_eq!(resolve("file:///home/u/app", None), Ok(host("/home/u/app")));
        assert_eq!(resolve("file://box/home/u/a%20b", Some("box")), Ok(host("/home/u/a b")));
        assert_eq!(resolve("file://localhost/", None), Ok(host("/")));
        assert_eq!(resolve("file:///home/u/../v/", None), Ok(host("/home/u/../v/")));
    }

    #[test]
    fn a_wsl_session_resolves_inside_its_distribution_never_as_a_host_path() {
        // Spec §11.3: the URI carries the distribution's hostname.
        let table = [
            ("file://ubuntu-box/home/u/app", Some("ubuntu-box"), "/home/u/app"),
            ("file://UBUNTU-BOX/home/u/app", Some("ubuntu-box"), "/home/u/app"),
            ("file:///home/u/app", Some("ubuntu-box"), "/home/u/app"),
            ("file://localhost/home/u/app", None, "/home/u/app"),
            ("file://ubuntu-box/", Some("ubuntu-box"), "/"),
            ("file://ubuntu-box/home/u/a%20b/%E6%96%87", Some("ubuntu-box"), "/home/u/a b/文"),
            ("file://ubuntu-box/home/u/100%25", Some("ubuntu-box"), "/home/u/100%"),
            // Kept as reported: nothing is normalised.
            ("file://ubuntu-box/home/u/../v//x/", Some("ubuntu-box"), "/home/u/../v//x/"),
            // A path that looks like a Windows drive is still a path inside the distribution.
            ("file://ubuntu-box/mnt/c/src", Some("ubuntu-box"), "/mnt/c/src"),
            ("file://ubuntu-box/C:/src", Some("ubuntu-box"), "/C:/src"),
        ];
        for (uri, hostname, path) in table {
            for style in [HostPathStyle::Windows, HostPathStyle::Posix] {
                assert_eq!(
                    resolve_file_uri_as(uri, &ubuntu(), hostname, style),
                    Ok(wsl(path)),
                    "{uri}"
                );
            }
        }
    }

    #[test]
    fn scenario_o_a_link_from_a_wsl_surface_opens_at_its_wsl_localhost_location() {
        // WSL's default hostname is the Windows computer name, so the same URI text means two
        // different files depending on the session that printed it.
        let uri = "file://DESKTOP-1/home/u/app/notes.md";
        let reported =
            resolve_file_uri_as(uri, &ubuntu(), Some("DESKTOP-1"), HostPathStyle::Windows).unwrap();
        assert_eq!(reported, wsl("/home/u/app/notes.md"));
        assert_eq!(
            translate(&reported, &ExecEnv::Host, &DistroMounts::default()),
            Ok(host("\\\\wsl.localhost\\Ubuntu\\home\\u\\app\\notes.md"))
        );
        // The same text from a host session is not a drive path, so it is refused.
        assert!(matches!(windows_host(uri, Some("DESKTOP-1")), Err(PathError::Relative { .. })));
    }

    #[test]
    fn a_uri_naming_another_host_is_an_error() {
        let foreign = |host: &str| Err(PathError::ForeignHost { host: host.into() });
        for style in [HostPathStyle::Windows, HostPathStyle::Posix] {
            for env in [ExecEnv::Host, ubuntu()] {
                let resolve = |uri, hostname| resolve_file_uri_as(uri, &env, hostname, style);
                // A remote shell reached over SSH from this session.
                assert_eq!(
                    resolve("file://build-server/home/u", Some("here")),
                    foreign("build-server")
                );
                assert_eq!(
                    resolve("file://build-server/C:/src", Some("here")),
                    foreign("build-server")
                );
                // Without a known hostname nothing but the empty host and localhost is local.
                assert_eq!(resolve("file://here/home/u", None), foreign("here"));
                assert_eq!(resolve("file://here/home/u", Some("")), foreign("here"));
                // Never a UNC path, never a WSL share by name.
                assert_eq!(resolve("file://server/share/x", Some("here")), foreign("server"));
                assert_eq!(
                    resolve("file://wsl.localhost/Ubuntu/home/u", Some("here")),
                    foreign("wsl.localhost")
                );
                // A prefix or a suffix of the hostname is another host.
                assert_eq!(
                    resolve("file://here.example.com/x", Some("here")),
                    foreign("here.example.com")
                );
                assert_eq!(resolve("file://user@here/x", Some("here")), foreign("user@here"));
                assert_eq!(resolve("file://here:80/x", Some("here")), foreign("here:80"));
            }
        }
    }

    #[test]
    fn malformed_uris_are_errors() {
        let resolve =
            |uri| resolve_file_uri_as(uri, &ubuntu(), Some("box"), HostPathStyle::Windows);
        for uri in [
            "",
            "/home/u",
            "home/u",
            "http://box/home/u",
            "https://example.com/",
            "files:///home/u",
            "file:",
            "file:home/u",
            "file://",
            "file://box",
            "ssh://box/home",
        ] {
            assert_eq!(resolve(uri), Err(PathError::NotFileUri), "{uri}");
        }
        for uri in ["file:///home/u/100%", "file:///home/%2", "file:///home/%zz", "file:///a%2x"] {
            assert_eq!(resolve(uri), Err(PathError::BadPercentEncoding), "{uri}");
        }
        assert_eq!(resolve("file:///home/%FF%FE"), Err(PathError::NotUnicode));
        assert_eq!(resolve("file:///home/a%00b"), Err(PathError::InvalidCharacter { ch: '\0' }));
    }

    #[test]
    fn control_characters_in_a_decoded_path_are_refused_in_every_environment() {
        let cases = [
            ("file:///home/u/a%0Ab", '\n'),
            ("file:///home/u/a%0Db", '\r'),
            ("file:///home/u/a%09b", '\t'),
            ("file:///home/u/a%1B%5D0;x%07", '\u{1b}'),
            ("file:///home/u/a%03", '\u{3}'),
            ("file:///home/u/a%7Fb", '\u{7f}'),
            ("file:///home/u/a%C2%9Bb", '\u{9b}'),
            ("file:///home/u/a%00b", '\0'),
            // Not escaped at all.
            ("file:///home/u/a\nb", '\n'),
            ("file:///home/u/a\u{1b}[31m", '\u{1b}'),
            ("file:///C:/src/a%0Ab", '\n'),
        ];
        for (uri, ch) in cases {
            for style in [HostPathStyle::Windows, HostPathStyle::Posix] {
                for env in [ExecEnv::Host, ubuntu()] {
                    assert_eq!(
                        resolve_file_uri_as(uri, &env, None, style),
                        Err(PathError::InvalidCharacter { ch }),
                        "{uri:?} {env:?} {style:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn queries_and_fragments_are_refused_unless_escaped() {
        let resolve =
            |uri| resolve_file_uri_as(uri, &ubuntu(), Some("box"), HostPathStyle::Windows);
        for uri in ["file:///home/u/x.rs#L10", "file:///home/u/x?y=1", "file://box/x?#"] {
            assert_eq!(resolve(uri), Err(PathError::UriQueryOrFragment), "{uri}");
        }
        // Escaped, they are ordinary characters of the name.
        assert_eq!(resolve("file:///home/u/a%23b%3Fc"), Ok(wsl("/home/u/a#b?c")));
    }

    #[test]
    fn the_distribution_of_the_session_is_validated() {
        let env = ExecEnv::Wsl { distro: "a b".into() };
        assert!(matches!(resolve_file_uri("file:///home", &env, None), Err(PathError::Distro(_))));
    }

    #[test]
    fn the_native_entry_point_uses_this_platforms_style() {
        let expected = if cfg!(windows) { HostPathStyle::Windows } else { HostPathStyle::Posix };
        assert_eq!(HostPathStyle::NATIVE, expected);
        let uri = if cfg!(windows) { "file:///C:/src" } else { "file:///src" };
        assert_eq!(
            resolve_file_uri(uri, &ExecEnv::Host, None),
            resolve_file_uri_as(uri, &ExecEnv::Host, None, expected)
        );
        assert!(resolve_file_uri(uri, &ExecEnv::Host, None).is_ok());
    }

    fn percent_encode(path: &str) -> String {
        let mut out = String::new();
        for byte in path.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~') {
                out.push(char::from(byte));
            } else {
                out.push_str(&format!("%{byte:02X}"));
            }
        }
        out
    }

    proptest! {
        /// Any absolute POSIX path survives encoding and resolution unchanged.
        #[test]
        fn encoded_posix_paths_round_trip(tail in "\\PC{0,40}") {
            let path = format!("/{tail}");
            let uri = format!("file://box{}", percent_encode(&path));
            let resolved = resolve_file_uri_as(&uri, &ubuntu(), Some("box"), HostPathStyle::Windows);
            prop_assert_eq!(resolved, Ok(wsl(&path)));
        }

        /// Arbitrary text never panics, and a WSL2 session never yields a host path.
        #[test]
        fn arbitrary_text_never_resolves_to_a_host_path_for_a_wsl_session(text in "\\PC{0,60}") {
            for candidate in [text.clone(), format!("file://{text}"), format!("file:///{text}")] {
                match resolve_file_uri_as(&candidate, &ubuntu(), Some("box"), HostPathStyle::Windows) {
                    Ok(EnvPath::Wsl { distro, path }) => {
                        prop_assert_eq!(distro, "Ubuntu");
                        prop_assert!(path.starts_with('/'));
                    }
                    Ok(EnvPath::Host(path)) => prop_assert!(false, "host path {:?}", path),
                    Err(_) => {}
                }
                let _ = windows_host(&candidate, Some("box"));
            }
        }
    }
}

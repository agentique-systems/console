//! The systemd user manager's environment (spec §6.7, Linux: "the session/systemd user
//! environment").
//!
//! The user manager keeps an environment block of its own, which the desktop session imports
//! into it (`systemctl --user import-environment`, `dbus-update-activation-environment
//! --systemd`), which `environment.d` files define, and which `systemctl --user
//! set-environment` changes at any time. Programs the manager starts get it. Console reads it
//! at every kernel start (`systemctl --user show-environment`), so that a long-running daemon
//! sees what changed after it started, as on Windows the registry is read at every start.
//!
//! `show-environment` prints one `NAME=value` line per variable. A value with characters a
//! shell would take specially is quoted: `$'…'` with C-style escapes (systemd 240 and later),
//! or `"…"` with backslash escapes (older releases). [`parse`] undoes both; a value that is not
//! quoted is taken as it is.
//!
//! Only the parser is platform-neutral; it is compiled into Windows test builds too.

use std::ffi::OsString;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::time::Duration;

/// Upper bound for one `systemctl --user show-environment` *(tunable)*: a user manager that
/// does not answer must not hold up a kernel's start for D-Bus's own 25 s.
#[cfg(target_os = "linux")]
pub(crate) const SHOW_ENVIRONMENT_TIMEOUT: Duration = Duration::from_secs(2);

/// Upper bound for what `show-environment` may print: environments are far smaller.
#[cfg(target_os = "linux")]
const OUTPUT_LIMIT: usize = 4 * 1024 * 1024;

/// The private socket of this user's systemd user manager (`$XDG_RUNTIME_DIR/systemd/private`),
/// when one runs: what `systemctl --user` and `systemd-run --user` talk to. `None` without
/// systemd, without a runtime directory, or without a manager for this user (a session that
/// logind does not know, a container, a system without user instances).
#[cfg(target_os = "linux")]
pub(crate) fn user_manager_socket() -> Option<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)?;
    let socket = runtime.join("systemd").join("private");
    (runtime.is_absolute() && socket.exists()).then_some(socket)
}

/// The user manager's environment as of now. `Ok(None)`: no user manager runs for this user.
/// `Err`: one runs, but `systemctl` could not be started, did not answer within `timeout`
/// (it is killed then), or failed; the text says which, and holds no value.
#[cfg(target_os = "linux")]
pub(crate) fn manager_environment(
    timeout: Duration,
) -> Result<Option<Vec<(OsString, OsString)>>, String> {
    if user_manager_socket().is_none() {
        return Ok(None);
    }
    show_environment(std::ffi::OsStr::new("systemctl"), timeout).map(Some)
}

/// What `<systemctl> --user --no-pager show-environment` prints, parsed; `Err` as
/// [`manager_environment`] says. `systemctl` is a parameter for the tests.
#[cfg(target_os = "linux")]
fn show_environment(
    systemctl: &std::ffi::OsStr,
    timeout: Duration,
) -> Result<Vec<(OsString, OsString)>, String> {
    use std::io::Read as _;
    use std::process::{Command, Stdio};

    let mut child = Command::new(systemctl)
        .args(["--user", "--no-pager", "show-environment"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("cannot start systemctl: {error}"))?;
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("systemctl has no standard output".to_owned());
    };
    let (sender, receiver) = std::sync::mpsc::channel();
    let reader = std::thread::Builder::new().name("procenv-systemd".to_owned()).spawn(move || {
        let mut output = Vec::new();
        let read = (&mut stdout).take(OUTPUT_LIMIT as u64 + 1).read_to_end(&mut output);
        // The receiver is gone after a timeout; nothing is left to report then.
        let _ = sender.send(read.map(|_| output));
    });
    if let Err(error) = reader {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("cannot start a reader thread: {error}"));
    }
    let output = receiver.recv_timeout(timeout);
    // Killing a process that has exited is harmless; this one is our child, not yet reaped.
    let _ = child.kill();
    let status = child.wait();
    let output = match output {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => return Err(format!("reading systemctl's output failed: {error}")),
        Err(_) => return Err(format!("systemctl did not answer within {timeout:?}")),
    };
    match status {
        Ok(status) if status.success() => {}
        Ok(status) => return Err(format!("systemctl --user show-environment failed: {status}")),
        Err(error) => return Err(format!("waiting for systemctl failed: {error}")),
    }
    if output.len() > OUTPUT_LIMIT {
        return Err(format!("systemctl printed more than {OUTPUT_LIMIT} bytes"));
    }
    Ok(parse(&output))
}

/// The variables of `systemctl --user show-environment` output: one `NAME=value` per line,
/// values unquoted as [`unquote`] does. Lines without `=` or with an empty name are skipped.
pub(crate) fn parse(output: &[u8]) -> Vec<(OsString, OsString)> {
    output
        .split(|byte| *byte == b'\n')
        .filter_map(|line| {
            let equals = line.iter().position(|byte| *byte == b'=')?;
            (equals > 0)
                .then(|| (bytes_to_os(&line[..equals]), bytes_to_os(&unquote(&line[equals + 1..]))))
        })
        .collect()
}

/// One value as `show-environment` printed it, unquoted: `$'…'` (C-style escapes: `\a \b \e
/// \f \n \r \t \v \\ \' \" \?`, octal `\NNN`, hexadecimal `\xHH`, Unicode `\uHHHH` and
/// `\UHHHHHHHH`), `"…"` (a backslash keeps the next character), or anything else as it is.
pub(crate) fn unquote(value: &[u8]) -> Vec<u8> {
    if let Some(inner) = value.strip_prefix(b"$'").and_then(|rest| rest.strip_suffix(b"'")) {
        return c_unescape(inner);
    }
    if value.len() >= 2
        && let Some(inner) = value.strip_prefix(b"\"").and_then(|rest| rest.strip_suffix(b"\""))
    {
        let mut out = Vec::with_capacity(inner.len());
        let mut bytes = inner.iter();
        while let Some(&byte) = bytes.next() {
            match byte {
                b'\\' => out.push(bytes.next().copied().unwrap_or(b'\\')),
                other => out.push(other),
            }
        }
        return out;
    }
    value.to_vec()
}

/// The text of a `$'…'` string: its escapes replaced by the bytes they stand for.
fn c_unescape(inner: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(inner.len());
    let mut i = 0;
    // Up to `max` digits of `radix` from `i`: their value and how many there were.
    let digits = |from: usize, radix: u32, max: usize| -> (u32, usize) {
        let mut value = 0u32;
        let mut count = 0;
        while count < max
            && let Some(digit) =
                inner.get(from + count).and_then(|b| char::from(*b).to_digit(radix))
        {
            value = value * radix + digit;
            count += 1;
        }
        (value, count)
    };
    while i < inner.len() {
        if inner[i] != b'\\' || i + 1 == inner.len() {
            out.push(inner[i]);
            i += 1;
            continue;
        }
        let escape = inner[i + 1];
        i += 2;
        let simple = match escape {
            b'a' => Some(0x07),
            b'b' => Some(0x08),
            b'e' | b'E' => Some(0x1b),
            b'f' => Some(0x0c),
            b'n' => Some(b'\n'),
            b'r' => Some(b'\r'),
            b't' => Some(b'\t'),
            b'v' => Some(0x0b),
            b'\\' | b'\'' | b'"' | b'?' => Some(escape),
            _ => None,
        };
        if let Some(byte) = simple {
            out.push(byte);
            continue;
        }
        match escape {
            b'0'..=b'7' => {
                let (value, count) = digits(i - 1, 8, 3);
                // Three octal digits may exceed a byte (`\777`); the low eight bits, as bash.
                out.push((value & 0xff) as u8);
                i += count - 1;
            }
            b'x' => match digits(i, 16, 2) {
                (_, 0) => out.extend_from_slice(b"\\x"),
                (value, count) => {
                    out.push(value as u8);
                    i += count;
                }
            },
            b'u' | b'U' => {
                let max = if escape == b'u' { 4 } else { 8 };
                match digits(i, 16, max) {
                    (_, 0) => out.extend_from_slice(&[b'\\', escape]),
                    (value, count) => {
                        let ch = char::from_u32(value).unwrap_or(char::REPLACEMENT_CHARACTER);
                        out.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
                        i += count;
                    }
                }
            }
            // An escape no shell knows: kept as written.
            other => out.extend_from_slice(&[b'\\', other]),
        }
    }
    out
}

#[cfg(unix)]
fn bytes_to_os(bytes: &[u8]) -> OsString {
    use std::os::unix::ffi::OsStringExt;
    OsString::from_vec(bytes.to_vec())
}

#[cfg(not(unix))]
fn bytes_to_os(bytes: &[u8]) -> OsString {
    String::from_utf8_lossy(bytes).into_owned().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `systemctl` that does not answer is cut off at [`SHOW_ENVIRONMENT_TIMEOUT`] (2 s) and
    /// killed, so a kernel's start waits no longer; one that answers is parsed.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_hung_systemctl_is_cut_off_at_two_seconds() {
        use std::os::unix::fs::PermissionsExt as _;
        use std::time::Instant;

        let dir = tempfile::tempdir().unwrap();
        let script = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
            path
        };
        let pid_file = dir.path().join("pid");
        let hung = script("hung", &format!("echo $$ > '{}'\nexec sleep 60", pid_file.display()));
        let began = Instant::now();
        let error = show_environment(hung.as_os_str(), SHOW_ENVIRONMENT_TIMEOUT).unwrap_err();
        let took = began.elapsed();
        assert!(error.contains("did not answer within"), "{error}");
        assert!(took >= SHOW_ENVIRONMENT_TIMEOUT, "{took:?}");
        assert!(took < SHOW_ENVIRONMENT_TIMEOUT + Duration::from_secs(2), "{took:?}");
        // It was killed, not left running.
        let pid = std::fs::read_to_string(&pid_file).unwrap();
        assert!(
            !std::path::Path::new(&format!("/proc/{}", pid.trim())).exists(),
            "the hung systemctl ({}) still runs",
            pid.trim()
        );
        let answers = script("answers", "printf 'A=1\\nB=$'\\''x\\\\ty'\\''\\n'");
        let parsed = show_environment(answers.as_os_str(), SHOW_ENVIRONMENT_TIMEOUT).unwrap();
        let pair = |name: &str, value: &str| (OsString::from(name), OsString::from(value));
        assert_eq!(parsed, [pair("A", "1"), pair("B", "x\ty")]);
    }

    fn pairs(output: &str) -> Vec<(String, String)> {
        parse(output.as_bytes())
            .into_iter()
            .map(|(n, v)| (n.to_string_lossy().into_owned(), v.to_string_lossy().into_owned()))
            .collect()
    }

    #[test]
    fn plain_and_quoted_values() {
        let output = "HOME=/home/u\n\
                      PATH=/usr/local/bin:/usr/bin\n\
                      CK_SPACE=$'a b'\n\
                      CK_LINES=$'one\\ntwo\\tthree'\n\
                      CK_QUOTES=$'it\\'s \"x\" \\\\ y'\n\
                      CK_ESC=$'\\033[0m\\e\\x41\\u00e9'\n\
                      CK_OLD=\"a \\\"b\\\" \\\\ \\$c\"\n\
                      CK_EQ=a=b=c\n\
                      CK_EMPTY=\n";
        assert_eq!(
            pairs(output),
            [
                ("HOME", "/home/u"),
                ("PATH", "/usr/local/bin:/usr/bin"),
                ("CK_SPACE", "a b"),
                ("CK_LINES", "one\ntwo\tthree"),
                ("CK_QUOTES", "it's \"x\" \\ y"),
                ("CK_ESC", "\u{1b}[0m\u{1b}A\u{e9}"),
                ("CK_OLD", "a \"b\" \\ $c"),
                ("CK_EQ", "a=b=c"),
                ("CK_EMPTY", ""),
            ]
            .map(|(n, v)| (n.to_owned(), v.to_owned()))
        );
    }

    #[test]
    fn lines_that_are_no_variables_are_skipped() {
        assert_eq!(pairs("\n=value\nno-equals\nA=1"), [("A".to_owned(), "1".to_owned())]);
        assert!(parse(b"").is_empty());
    }

    #[test]
    fn escapes_at_the_edges() {
        assert_eq!(unquote(b"$''"), b"");
        assert_eq!(unquote(b"$'\\'"), b"\\", "a lone backslash at the end stays");
        assert_eq!(unquote(b"$'\\q'"), b"\\q", "an unknown escape stays as written");
        assert_eq!(unquote(b"$'\\x'"), b"\\x");
        assert_eq!(unquote(b"$'\\0'"), b"\0");
        assert_eq!(unquote(b"$'\\101\\1012'"), b"AA2", "at most three octal digits");
        assert_eq!(unquote(b"$'\\303\\251'"), "\u{e9}".as_bytes(), "UTF-8 as octal bytes");
        assert_eq!(unquote(b"$'\\U0001F600'"), "\u{1f600}".as_bytes());
        assert_eq!(unquote(b"\""), b"\"", "one quote is no quoted value");
        assert_eq!(unquote(b"$'unterminated"), b"$'unterminated");
    }
}

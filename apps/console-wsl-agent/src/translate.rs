//! Path translation inside the distribution (spec §13.4: "Translation runs inside the
//! distribution (through the agent, using `wslpath` rules), never by string rewriting"; host.md
//! "Paths and links").
//!
//! `wslpath` is found on the agent's `PATH` (WSL puts it in `/usr/bin` and `/bin`) and run
//! with the path as one argument after `--`: no shell, and a path is never read as an option
//! (A-1 also refuses a path that is not absolute). It gets [`TIMEOUT`] and its output is read
//! up to [`MAX_OUTPUT`] bytes.

use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use console_wsl::protocol::{Direction, MAX_TEXT, Translation};

/// How long `wslpath` may take.
pub const TIMEOUT: Duration = Duration::from_secs(2);

/// The most output read from `wslpath`.
const MAX_OUTPUT: u64 = MAX_TEXT as u64 + 1;

/// `wslpath` on `PATH`, if any.
fn wslpath() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("wslpath"))
        .find(|candidate| candidate.is_file())
}

/// Translates `path` with `wslpath -u` (to the distribution) or `-w` (to Windows).
pub fn translate(to: Direction, path: &[u8]) -> Translation {
    let Some(program) = wslpath() else { return Translation::Failed };
    let flag = match to {
        Direction::ToLinux => "-u",
        Direction::ToWindows => "-w",
    };
    let mut command = Command::new(program);
    command
        .arg(flag)
        .arg("--")
        .arg(std::ffi::OsStr::from_bytes(path))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let Ok(mut child) = command.spawn() else { return Translation::Failed };
    let Some(stdout) = child.stdout.take() else { return Translation::Failed };
    let reader = std::thread::spawn(move || {
        let mut output = Vec::new();
        let _ = stdout.take(MAX_OUTPUT).read_to_end(&mut output);
        output
    });
    let deadline = Instant::now() + TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let output = reader.join().unwrap_or_default();
    answer(status.map(|status| status.success()), &output)
}

/// The answer from how `wslpath` ended (`None`: it did not, in time) and what it printed.
fn answer(success: Option<bool>, output: &[u8]) -> Translation {
    match success {
        None => Translation::Failed,
        Some(false) => Translation::None,
        Some(true) => {
            let line = output.strip_suffix(b"\n").unwrap_or(output);
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            let usable = !line.is_empty()
                && line.len() <= MAX_TEXT
                && !line.iter().any(|byte| *byte < 0x20 || *byte == 0x7f);
            if usable { Translation::Path(line.to_vec()) } else { Translation::Failed }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_are_read_strictly() {
        assert_eq!(answer(Some(true), b"/mnt/c/x\n"), Translation::Path(b"/mnt/c/x".to_vec()));
        assert_eq!(
            answer(Some(true), b"\\\\wsl.localhost\\U\\home\r\n"),
            Translation::Path(b"\\\\wsl.localhost\\U\\home".to_vec())
        );
        assert_eq!(answer(Some(false), b"wslpath: bad\n"), Translation::None);
        assert_eq!(answer(None, b"/x\n"), Translation::Failed);
        assert_eq!(answer(Some(true), b""), Translation::Failed);
        assert_eq!(answer(Some(true), b"/a\nb\n"), Translation::Failed, "two lines");
        assert_eq!(answer(Some(true), &vec![b'a'; MAX_TEXT + 1]), Translation::Failed);
    }
}

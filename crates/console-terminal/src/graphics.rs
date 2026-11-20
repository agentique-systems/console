//! Kitty graphics commands while image rendering is off (spec §5.6, §9.4, §9.5, §12.1, §12.2).
//!
//! The marker scanner takes every complete 7-bit APC out of the stream ([`crate::Marker::Apc`],
//! at most [`crate::ScanLimits::max_apc_payload`] bytes; a longer one is dropped whole). An APC
//! cut short (by an `ESC` that does not start ST, by CAN or SUB, or by the end of the stream)
//! and one with an 8-bit introducer inside a sequence reach the library, which stores no image,
//! buffers no APC payload, and keeps its own file media off (ADR-103): it drops them.
//! [`classify`] is Console's policy for the commands the scanner takes out:
//!
//! | Command | What Console does |
//! |---|---|
//! | Transmission from a file (`t=f`), a temporary file the terminal would delete afterwards (`t=t`), shared memory (`t=s`), or any medium Console does not know | **Rejected**: the terminal never reads, opens, or deletes anything a stream names |
//! | Direct transmission (`t=d`, the default), its further chunks (`m=1`), queries (`a=q`), placements, deletions | **Discarded** while rendering is off (P1); nothing is kept from one chunk to the next |
//! | Any other APC | Not graphics; discarded |
//!
//! File-based media are rejected whoever sends them: spec §9.4 accepts them only from local
//! kernel sessions and never from a nested remote session, and a session host cannot tell
//! whether the stream comes from `ssh` running inside a local shell (spec §12.4, "a feature that
//! cannot establish a safe trust boundary stays disabled until it can"). No command is
//! answered, not even a query: a program that asks sees a terminal without the protocol and
//! falls back to text. Direct transmission is bounded because nothing is assembled: a
//! transmission of any length costs at most one APC payload at a time.

/// Where a kitty graphics transmission takes its data from (the `t` key).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Medium {
    /// `t=d`, or no `t`: the data is the command's own payload.
    Direct,
    /// `t=f`: a file the terminal would read.
    File,
    /// `t=t`: a temporary file the terminal would read and then delete.
    TempFile,
    /// `t=s`: a shared-memory object the terminal would read.
    SharedMemory,
    /// Any other value: a medium Console does not know.
    Unknown,
}

/// What Console does with an APC the scanner took out (see the module documentation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Graphics {
    /// Not a kitty graphics command: an APC of another protocol.
    NotGraphics,
    /// A command that names something for the terminal to read: rejected.
    Rejected(Medium),
    /// A command that carries its own data, or none: discarded while rendering is off.
    Discarded,
}

/// The policy for `apc`, the bytes between `ESC _` and `ST` (spec §9.4, §12.2).
#[must_use]
pub fn classify(apc: &[u8]) -> Graphics {
    let Some(command) = apc.strip_prefix(b"G") else { return Graphics::NotGraphics };
    // Control data `key=value,…`, then optionally `;` and the payload. A later key overrides an
    // earlier one, as in kitty.
    let control = command.split(|&byte| byte == b';').next().unwrap_or_default();
    let medium = control
        .rsplit(|&byte| byte == b',')
        .find_map(|pair| pair.strip_prefix(b"t="))
        .map_or(Medium::Direct, |value| match value {
            b"d" => Medium::Direct,
            b"f" => Medium::File,
            b"t" => Medium::TempFile,
            b"s" => Medium::SharedMemory,
            _ => Medium::Unknown,
        });
    match medium {
        Medium::Direct => Graphics::Discarded,
        medium => Graphics::Rejected(medium),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DefaultEmulator, ScreenOptions};

    #[test]
    fn media_that_read_something_are_rejected() {
        for (apc, medium) in [
            (&b"Ga=T,t=f;L2V0Yy9wYXNzd2Q="[..], Medium::File),
            (b"Gt=t,f=100,i=7;L3RtcC90dHktZ3JhcGhpY3MtcHJvdG9jb2wucG5n", Medium::TempFile),
            (b"Ga=t,t=s,s=1,v=1;L2tpdHR5LXNobQ==", Medium::SharedMemory),
            (b"Ga=T,t=x;AAAA", Medium::Unknown),
            (b"Gt=", Medium::Unknown),
            // The last `t` counts.
            (b"Gt=d,t=f;L2V0Yy9wYXNzd2Q=", Medium::File),
        ] {
            assert_eq!(classify(apc), Graphics::Rejected(medium), "{}", apc.escape_ascii());
        }
    }

    #[test]
    fn commands_without_a_named_source_are_discarded() {
        for apc in [
            &b"Ga=T,f=100;iVBORw0KGgo="[..],
            b"Gt=d,m=1;AAAA",
            b"Gm=1;AAAA",
            b"Gm=0",
            b"Gi=31,a=q;AAAA",
            b"Ga=p,i=31",
            b"Ga=d",
            b"Gt=f,t=d;AAAA",
            // `a=t` is the action, not the medium; a `t=` in the payload is not control data.
            b"Ga=t;dD1m",
            b"Ga=T;t=f",
            b"G",
        ] {
            assert_eq!(classify(apc), Graphics::Discarded, "{}", apc.escape_ascii());
        }
    }

    #[test]
    fn other_apcs_are_not_graphics() {
        for apc in [&b""[..], b"g", b"Xt=f", b" Gt=f"] {
            assert_eq!(classify(apc), Graphics::NotGraphics, "{}", apc.escape_ascii());
        }
    }

    /// Spec §9.4, §12.2: the library does nothing with a kitty graphics command that reaches it
    /// past the scanner (an 8-bit APC introducer inside a sequence, or the 7-bit form fed to the
    /// emulator directly): a temporary file it names is not deleted, a query is not answered,
    /// and the text after the command is shown.
    #[test]
    fn the_library_acts_on_no_graphics_command() {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("tty-graphics-protocol-console-{}-{n}.rgb", std::process::id());
        let path = std::env::temp_dir().join(name);
        std::fs::write(&path, [1u8, 2, 3]).unwrap();
        let encoded = base64(path.to_string_lossy().as_bytes());
        for introducer in [&b"\x1b_"[..], b"\x1b\x9f"] {
            let mut emulator = DefaultEmulator::new(40, 4, ScreenOptions::default()).unwrap();
            let commands = [
                format!("Gi=31,a=T,t=t,f=24,s=1,v=1;{encoded}"),
                format!("Gi=32,a=T,t=f,f=24,s=1,v=1;{encoded}"),
                "Gi=33,a=q,s=1,v=1,f=24;AAAA".to_owned(),
            ];
            let mut stream = Vec::new();
            for command in &commands {
                stream.extend_from_slice(introducer);
                stream.extend_from_slice(command.as_bytes());
                stream.extend_from_slice(b"\x1b\\");
            }
            stream.extend_from_slice(b"after");
            emulator.feed_all(&stream);
            assert_eq!(emulator.take_replies(), b"", "{}", introducer.escape_ascii());
            assert_eq!(emulator.row(0).text, "after", "{}", introducer.escape_ascii());
            assert_eq!(std::fs::read(&path).unwrap(), [1, 2, 3], "the file is untouched");
        }
        std::fs::remove_file(&path).unwrap();
    }

    /// An APC cut short passes the marker scanner as terminal bytes; the library drops it: a
    /// temporary file it names is untouched, nothing is answered, and the text after it shows.
    #[test]
    fn a_cut_short_apc_reaches_the_library_and_does_nothing() {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("tty-graphics-protocol-cut-{}-{n}.rgb", std::process::id());
        let path = std::env::temp_dir().join(name);
        std::fs::write(&path, [4u8, 5, 6]).unwrap();
        let command = format!(
            "\x1b_Gi=41,a=T,t=t,f=24,s=1,v=1;{}",
            base64(path.to_string_lossy().as_bytes())
        );
        for cut in [&b"\x18"[..], b"\x1a", b"\x1b[0m", b"\x1b_Gi=42,a=q;AAAA\x18"] {
            let stream = [command.as_bytes(), cut, b"after"].concat();
            let mut scanner = crate::MarkerScanner::default();
            let mut emulator = DefaultEmulator::new(40, 4, ScreenOptions::default()).unwrap();
            for chunk in scanner.feed(&stream) {
                match chunk {
                    crate::Chunk::Vt(bytes) => emulator.feed_all(bytes),
                    crate::Chunk::Marker(marker) => panic!("not cut short: {marker:?}"),
                }
            }
            assert_eq!(emulator.take_replies(), b"", "{}", cut.escape_ascii());
            assert_eq!(emulator.row(0).text, "after", "{}", cut.escape_ascii());
            assert_eq!(std::fs::read(&path).unwrap(), [4, 5, 6], "the file is untouched");
        }
        // Unterminated at the end of the stream: the scanner hands it on when the stream ends.
        let mut scanner = crate::MarkerScanner::default();
        let mut emulator = DefaultEmulator::new(40, 4, ScreenOptions::default()).unwrap();
        for chunk in scanner.feed(command.as_bytes()) {
            if let crate::Chunk::Vt(bytes) = chunk {
                emulator.feed_all(bytes);
            }
        }
        emulator.feed_all(&scanner.finish().vt);
        assert_eq!(emulator.take_replies(), b"");
        assert_eq!(std::fs::read(&path).unwrap(), [4, 5, 6], "the file is untouched");
        std::fs::remove_file(&path).unwrap();
    }

    /// Standard base64 with padding (RFC 4648), for the test's payloads.
    fn base64(bytes: &[u8]) -> String {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let word = chunk.iter().fold(0u32, |word, &byte| word << 8 | u32::from(byte))
                << (8 * (3 - chunk.len()));
            for index in 0..4 {
                if index <= chunk.len() {
                    out.push(char::from(ALPHABET[(word >> (18 - 6 * index) & 63) as usize]));
                } else {
                    out.push('=');
                }
            }
        }
        out
    }
}

//! A probe program for the channel tests (spec §4.3: only the shell can use the channel): this
//! test binary, started inside a shell session with `CK_PROBE` set, reports whether it can
//! reach the kernel channel's pipe ends. Without `CK_PROBE` the test does nothing.
//!
//! `CK_PROBE` is `LABEL;NAMES[;GO_FILE]`: `NAMES` are pipe-end names, comma-separated, in pairs
//! (read end of the pipe from the host, write end of the pipe to the host). With a `GO_FILE`,
//! the probe first waits until that file exists and appends the names it contains. It prints
//! one line, `CKPROBE LABEL STATE…`, one state per name:
//!
//! * `absent`: the number is not an open pipe end in this process;
//! * `dead`: it is, but the pipe has no other end (reading ends at once, writing fails);
//! * `live`: it is, and the pipe works: this process could read or write the channel.

use std::io::{Read, Write};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use console_pty::InheritedPipe;

#[test]
fn channel_probe() {
    let Ok(spec) = std::env::var("CK_PROBE") else { return };
    let mut parts = spec.split(';');
    let label = parts.next().unwrap_or("?").to_owned();
    let mut names: Vec<String> = parts
        .next()
        .unwrap_or("")
        .split(',')
        .filter(|n| !n.is_empty())
        .map(str::to_owned)
        .collect();
    if let Some(go) = parts.next() {
        let deadline = Instant::now() + Duration::from_secs(60);
        let more = loop {
            if let Ok(text) = std::fs::read_to_string(go)
                && text.ends_with('\n')
            {
                break text;
            }
            if Instant::now() > deadline {
                println!("CKPROBE {label} timeout");
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        names.extend(more.trim().split(',').filter(|n| !n.is_empty()).map(str::to_owned));
    }
    let states: Vec<&str> =
        names.iter().enumerate().map(|(i, name)| state(name, i % 2 == 0)).collect();
    println!("CKPROBE {label} {}", states.join(" "));
}

/// What this process can do with pipe end `name`. A live read end could block a read, so the
/// read runs on a thread and two seconds of silence count as live.
fn state(name: &str, read_end: bool) -> &'static str {
    // SAFETY: the probe is a fresh process that owns nothing but its standard streams; each
    // name is claimed once, and a name that is not an open pipe end is refused.
    let Ok(mut file) = (unsafe { InheritedPipe::claim(name) }) else { return "absent" };
    if read_end {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(file.read(&mut [0u8; 1]));
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(0) | Err(_)) => "dead",
            Ok(Ok(_)) | Err(_) => "live",
        }
    } else {
        // A message nobody knows: a receiver ignores it (k0), so a live channel is not harmed.
        match file.write_all(b"ck-probe\n") {
            Err(_) => "dead",
            Ok(()) => "live",
        }
    }
}

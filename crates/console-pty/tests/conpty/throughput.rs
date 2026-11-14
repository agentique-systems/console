//! Brief item 9: plain-text throughput through each build. A feasibility reading for M-06,
//! not a gate.
//!
//! The default run pushes 8 MiB so the suite stays fast. The number in the spike report comes
//! from `CONSOLE_PTY_FLOOD_MIB=100` (the brief's 100 MB).

use std::io::Read;
use std::time::{Duration, Instant};

use console_pty::conpty::{ConptyApi, ConptySession};

use crate::common::{Which, both_builds, find, fixture_config, measure};

const END: &[u8] = b"<<FLOOD-END ";

fn flood_mib() -> usize {
    match std::env::var("CONSOLE_PTY_FLOOD_MIB") {
        Ok(value) => value.parse().expect("CONSOLE_PTY_FLOOD_MIB must be a number of mebibytes"),
        Err(_) => 8,
    }
}

/// The byte count in a complete `<<FLOOD-END n>>` marker, if `window` holds one.
fn end_marker(window: &[u8]) -> Option<u64> {
    let digits = find(window, END)? + END.len();
    let len = find(&window[digits..], b">>")?;
    std::str::from_utf8(&window[digits..digits + len]).ok()?.parse().ok()
}

fn throughput(which: Which, api: &ConptyApi) {
    let mib = flood_mib();
    // The fixture writes 64 KiB per WriteFile call; the reader uses a 64 KiB buffer and
    // discards what it reads.
    let cfg = fixture_config(&["flood", &mib.to_string(), "64"]);
    let started = Instant::now();
    let (session, mut reader, _input) = ConptySession::spawn(api, &cfg).expect("spawn");

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 64 * 1024];
        let mut total = 0u64;
        // Only the start and end of each read are searched for the end marker (it is the last
        // thing the child writes), so the reader stays far faster than any console host.
        let mut window: Vec<u8> = Vec::new();
        let mut reported = false;
        loop {
            let n = reader.read(&mut buf).unwrap_or(0);
            if n == 0 {
                break;
            }
            total += n as u64;
            if reported {
                continue;
            }
            let head = n.min(64);
            let tail_start = head.max(n.saturating_sub(256));
            for piece in [&buf[..head], &buf[tail_start..n]] {
                window.extend_from_slice(piece);
                if let Some(bytes_in) = end_marker(&window) {
                    let _ = done_tx.send((Instant::now(), bytes_in, total));
                    reported = true;
                    break;
                }
            }
            let excess = window.len().saturating_sub(512);
            window.drain(..excess);
        }
    });

    // 100 MiB at 1 MiB/s would be 100 s; allow a slow host without ever hanging.
    let limit = Duration::from_secs(30 + 4 * mib as u64);
    let (finished, bytes_in, bytes_out) = done_rx.recv_timeout(limit).unwrap_or_else(|_| {
        panic!("{} build: {mib} MiB did not get through within {limit:?}", which.name())
    });
    let elapsed = finished - started;
    assert_eq!(session.wait(Duration::from_secs(15)).expect("wait"), Some(0));
    drop(session);

    assert!(bytes_in >= (mib * 1024 * 1024) as u64);
    let rate = bytes_in as f64 / (1024.0 * 1024.0) / elapsed.as_secs_f64();
    measure(
        which,
        &format!("throughput-{mib}mib"),
        &format!(
            "{rate:.1} MiB/s ({bytes_in} bytes written by the child in 64 KiB writes, \
             {bytes_out} bytes read from the pipe by then, {:.2} s from spawn to the end \
             marker; 80-column lines, 80x24 terminal, 64 KiB reader, debug build of the harness)",
            elapsed.as_secs_f64()
        ),
    );
    assert!(rate > 0.2, "{} build: implausibly slow ({rate:.2} MiB/s)", which.name());
}
both_builds!(flood, super::throughput);

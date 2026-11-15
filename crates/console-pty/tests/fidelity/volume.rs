//! Order under volume (spec §5.2 "bytes are processed strictly in order, and every marker takes
//! effect at its exact byte position"; §5.8 MUST 2): marker candidates interleaved with 50 MiB
//! of plain text, written in writes of 1 byte to 64 KiB, so that write boundaries fall inside
//! markers. This is output volume from one test child, not CPU load.

use std::time::{Duration, Instant};

use console_pty::conpty::ConptyApi;

use crate::harness::{Script, Which, both_builds, brief, find, record, spawn};

#[path = "../../src/bin/fidelity_fixture/stream.rs"]
mod stream;

/// MiB written per run; `CONSOLE_FIDELITY_VOLUME_MIB` overrides it.
fn volume_mib() -> usize {
    std::env::var("CONSOLE_FIDELITY_VOLUME_MIB").ok().and_then(|v| v.parse().ok()).unwrap_or(50)
}

const SEED: u64 = 0x005e_ede1;

/// `out` with every `CR CR LF` turned into `CR LF`, and how many there were. The console adds a
/// CR in front of an LF that starts a write (recorded in ADR-015); the stream never contains
/// `CR CR LF` itself.
fn without_doubled_cr(out: &[u8]) -> (Vec<u8>, usize) {
    let mut kept = Vec::with_capacity(out.len());
    let mut doubled = 0;
    for (i, &byte) in out.iter().enumerate() {
        if byte == b'\r' && out.get(i + 1) == Some(&b'\r') && out.get(i + 2) == Some(&b'\n') {
            doubled += 1;
            continue;
        }
        kept.push(byte);
    }
    (kept, doubled)
}

fn volume(which: Which, api: &ConptyApi) {
    let mib = volume_mib();
    let expected = stream::generate(SEED, mib * 1024 * 1024);
    let lf_first = {
        let mut at = 0;
        let mut count = 0;
        for size in &expected.writes {
            count += usize::from(expected.data[at] == b'\n');
            at += size;
        }
        count
    };
    let mut script = Script::new();
    script.step("ocp:65001").step("icp:65001").step(format!("vol:{SEED}:{mib}"));
    let started = Instant::now();
    let run = spawn(api, &script, 80, 24);
    let ended = run.cap.wait_for(b"<<VOL-END>>", Duration::from_secs(600)).is_some();
    let elapsed = started.elapsed();
    run.cap.settle(Duration::from_millis(300), Duration::from_secs(5));
    let out = run.cap.snapshot();
    drop(run);
    assert!(ended, "{} build: the end of the stream did not arrive", which.name());

    // Every marker, in order: each must be found byte-exact after the previous one.
    let mut found = 0;
    let mut in_place = 0;
    let mut pos = 0;
    let mut in_order = true;
    for range in &expected.markers {
        let marker = &expected.data[range.clone()];
        match find(&out[pos..], marker) {
            Some(rel) => {
                found += 1;
                let at = pos + rel;
                // In place: the 24 bytes of text written before it arrived right before it.
                let before = &expected.data[range.start.saturating_sub(24)..range.start];
                if out[..at].ends_with(before) {
                    in_place += 1;
                }
                pos = at + marker.len();
            }
            None => {
                if find(&out, marker).is_some() {
                    in_order = false;
                }
            }
        }
    }
    let mut text = format!(
        "{mib} MiB ({} bytes) in {} writes with {} markers; {} bytes out in {:.2} s ({:.1} MiB/s)\n\
         - markers found byte-exact, in order: {found} of {}; out of order: {}\n\
         - markers whose preceding 24 bytes of text arrived right before them: {in_place}\n",
        expected.data.len(),
        expected.writes.len(),
        expected.markers.len(),
        out.len(),
        elapsed.as_secs_f64(),
        mib as f64 / elapsed.as_secs_f64(),
        expected.markers.len(),
        !in_order,
    );
    if which == Which::Pinned {
        let noise = console_pty::pin::STARTUP_NOISE;
        let body = out.strip_prefix(noise).expect("the stream starts with the start-up noise");
        let (body, doubled) = without_doubled_cr(body);
        let mut want = expected.data.clone();
        want.extend_from_slice(b"<<VOL-END>>\r\n");
        let first_difference = body.iter().zip(&want).position(|(a, b)| a != b);
        text.push_str(&format!(
            "- after the start-up noise, the output equals the input byte for byte: {}; \
             CR CR LF where an LF started a write: {doubled} (writes starting with LF: {lf_first})\n",
            body == want,
        ));
        if body != want {
            let at = first_difference.unwrap_or(body.len().min(want.len()));
            text.push_str(&format!(
                "- first difference at byte {at}: got `{}`, want `{}`\n",
                brief(&body[at..(at + 80).min(body.len())], 120),
                brief(&want[at..(at + 80).min(want.len())], 120),
            ));
        }
        record(which, "volume", &text);
        assert_eq!(found, expected.markers.len(), "{text}");
        assert!(body == want, "{text}");
        assert_eq!(doubled, lf_first, "{text}");
    } else {
        record(which, "volume", &text);
    }
}
both_builds!(markers_in_volume, super::volume);

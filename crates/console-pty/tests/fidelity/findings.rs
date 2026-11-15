//! The recorded findings: what each build does to each case, as measured on Windows 10 22H2
//! (build 19045.6466) with the pinned build of `console_pty::pin`. Evidence and discussion:
//! `docs/progress/spikes/E1.md`.
//!
//! The pinned build is recorded exactly. The in-box build of Windows 10 renders text in frames
//! and its exact outcomes vary between runs (the same case arrived intact in one run and ahead
//! of its text in the next), so only the in-box findings that held in every run are asserted;
//! everything else is recorded, not asserted.

use crate::harness::Which;
use crate::probe::Outcome;

/// Marker forms that are not an OSC introduced by `ESC ]`.
fn not_an_esc_osc(label: &str) -> bool {
    ["dcs ", "apc ", "pm ", "osc-c1-8bit "].iter().any(|form| label.starts_with(form))
}

/// Whether the marker is cut across console writes in this case. A 256-byte write holds the
/// whole case of a 64-byte marker, so that one is not a cut.
fn is_cut(label: &str) -> bool {
    let cut = ["after the first byte", "after ESC + introducer", "inside the number"]
        .iter()
        .chain(&["after the introducer", "mid-payload", "before the terminator"])
        .chain(&["inside the terminator", "one byte per write", "7-byte writes"])
        .any(|what| label.contains(what));
    cut || (label.contains("256-byte writes") && !label.contains(" 64 B"))
        || label.contains("split with a resize")
}

/// Whether `outcome` is the recorded finding for the sequence case `label` (`<id>, <write
/// pattern>`) on `which`.
pub fn sequence_expected(which: Which, label: &str, outcome: &Outcome) -> bool {
    match which {
        // Every sequence, in every write pattern, byte-exact and in place.
        Which::Pinned => *outcome == Outcome::Intact,
        Which::Inbox => {
            let intact = matches!(outcome, Outcome::Intact | Outcome::IntactAround(_));
            if label.starts_with("kgp-") {
                // APC is not parsed: the introducer is swallowed and the payload printed.
                !intact
            } else if label.starts_with("osc0-title") || label.starts_with("osc2-title") {
                // Titles are re-emitted by the host's renderer as `OSC 0 ; title BEL`.
                *outcome != Outcome::Intact
            } else if label.contains(", one write") {
                // Written with the text before it, a sequence overtakes that text.
                *outcome != Outcome::Intact
            } else {
                true
            }
        }
    }
}

/// Whether `outcome` is the recorded finding for the marker case `label` on `which`.
pub fn marker_expected(which: Which, label: &str, outcome: &Outcome) -> bool {
    match which {
        Which::Pinned => {
            // Raw 8-bit C1 bytes are not UTF-8: each becomes U+FFFD. Non-ASCII payload bytes
            // under the default (OEM) code page are transcoded from it. Everything else
            // arrives byte-exact, exactly where it was written.
            let transcoded = label.starts_with("osc-c1-8bit ")
                || (label.contains(" utf8 ") && label.ends_with("default code page"));
            if transcoded {
                matches!(outcome, Outcome::Altered(_))
            } else {
                *outcome == Outcome::Intact
            }
        }
        Which::Inbox => {
            let intact = matches!(outcome, Outcome::Intact | Outcome::IntactAround(_));
            if not_an_esc_osc(label) {
                // DCS, APC, and PM are not parsed: the introducer is swallowed and the payload
                // printed as text. 8-bit C1 bytes are not UTF-8.
                !intact
            } else if is_cut(label) {
                // An OSC cut across console writes is never forwarded intact.
                !intact
            } else if (label.starts_with("osc-st ") || label.starts_with("osc-bel "))
                && (label.contains("one write per case") || label.contains("code page"))
            {
                // An OSC written in one console write with the text before it is never exactly
                // where it was written: it overtakes the text, or the frame around it changes.
                *outcome != Outcome::Intact
            } else {
                true
            }
        }
    }
}

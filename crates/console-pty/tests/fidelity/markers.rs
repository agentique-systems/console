//! Candidate forms of the kernel markers (spec §4.3 "Console-private OSC sequences carrying the
//! `run_id` and a per-run, single-use token", §5.2, §12.2 "marker payloads 4 KiB"): which forms
//! arrive byte-exact and at their position relative to the text around them, through each
//! build, wherever the shell integration may have to write them.

use std::io::Write;
use std::time::Duration;

use console_pty::conpty::ConptyApi;

use crate::harness::{TIMEOUT, Which, both_builds, brief, find, record, spawn, unique};
use crate::probe::{
    Case, Outcome, Pattern, UTF8, classify, row, run_cases, run_cases_with, timing,
};

/// A candidate marker form: introducer, payload, terminator.
#[derive(Debug, Clone, Copy)]
pub struct Form {
    pub id: &'static str,
    pub open: &'static [u8],
    pub close: &'static [u8],
    pub sizes: &'static [usize],
}

/// The OSC number standing in for Console's private one (not registered by any terminal this
/// suite knows of; the kernel protocol ADR fixes the real number).
pub const FORMS: &[Form] = &[
    Form { id: "osc-st", open: b"\x1b]7717;", close: b"\x1b\\", sizes: &[64, 1024, 4096] },
    Form { id: "osc-bel", open: b"\x1b]7717;", close: b"\x07", sizes: &[64, 1024, 4096] },
    Form { id: "dcs", open: b"\x1bP7717z", close: b"\x1b\\", sizes: &[64, 1024, 4096] },
    Form { id: "apc", open: b"\x1b_C7717;", close: b"\x1b\\", sizes: &[64, 1024, 4096] },
    Form { id: "pm", open: b"\x1b^7717;", close: b"\x1b\\", sizes: &[64, 1024, 4096] },
    // C1 controls as UTF-8 (U+009D OSC ... U+009C ST) and as raw 8-bit bytes.
    Form { id: "osc-c1-utf8", open: b"\xc2\x9d7717;", close: b"\xc2\x9c", sizes: &[64] },
    Form { id: "osc-c1-8bit", open: b"\x9d7717;", close: b"\x9c", sizes: &[64] },
];

/// A marker of `form` with a payload of exactly `size` bytes that starts with a unique nonce.
/// Returns the marker and its nonce. The payload looks like what an integration writes:
/// `key=value` pairs of hex digits.
pub fn marker(form: &Form, size: usize) -> (Vec<u8>, Vec<u8>) {
    let nonce = format!("n{:06x};", unique()).into_bytes();
    let mut payload = nonce.clone();
    let filler = b"k=0123456789abcdef;";
    while payload.len() < size {
        payload.push(filler[payload.len() % filler.len()]);
    }
    payload.truncate(size);
    ([form.open, &payload, form.close].concat(), nonce[..nonce.len() - 1].to_vec())
}

/// Where the integration may have to write a marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Position {
    LineStart,
    MidLine,
    EndOfOutput,
    PartialLine,
    AfterCup,
    AfterCub,
    AfterSgr,
    AfterOsc,
    ScrollAfterLf,
    ScrollBeforeLf,
    ScrollRegion,
    AfterAltScreen,
}

pub const POSITIONS: &[Position] = &[
    Position::LineStart,
    Position::MidLine,
    Position::EndOfOutput,
    Position::PartialLine,
    Position::AfterCup,
    Position::AfterCub,
    Position::AfterSgr,
    Position::AfterOsc,
    Position::ScrollAfterLf,
    Position::ScrollBeforeLf,
    Position::ScrollRegion,
    Position::AfterAltScreen,
];

impl Position {
    pub fn label(self) -> &'static str {
        match self {
            Position::LineStart => "line start",
            Position::MidLine => "mid-line",
            Position::EndOfOutput => "end of output",
            Position::PartialLine => "after a partial line",
            Position::AfterCup => "after CUP",
            Position::AfterCub => "after CUB",
            Position::AfterSgr => "after SGR",
            Position::AfterOsc => "after OSC 9;9",
            Position::ScrollAfterLf => "after a scrolling LF",
            Position::ScrollBeforeLf => "before a scrolling LF",
            Position::ScrollRegion => "scroll region",
            Position::AfterAltScreen => "after leaving alt screen",
        }
    }

    /// Whether the output stops after the marker (the end of a run).
    fn pauses(self) -> bool {
        matches!(self, Position::EndOfOutput | Position::PartialLine)
    }

    /// A case for a marker at this position.
    pub fn case(self, id: String, seq: &[u8], key: &[u8], own_write: bool) -> Case {
        let mut case = Case::new(id, self.label(), seq);
        case.key = key.to_vec();
        case.trail = b"\r\n".to_vec();
        match self {
            Position::LineStart => case.mid_before = b"\r\n".to_vec(),
            Position::MidLine => {}
            Position::EndOfOutput => case.mid_before = b"\r\n".to_vec(),
            Position::PartialLine => case.lead = b"Password: ".to_vec(),
            Position::AfterCup => case.mid_before = b"\x1b[5;10H".to_vec(),
            Position::AfterCub => {
                case.lead = b"abcdef".to_vec();
                case.mid_before = b"\x1b[3D".to_vec();
            }
            Position::AfterSgr => {
                case.mid_before = b"\x1b[1;31m".to_vec();
                case.mid_after = b"\x1b[m".to_vec();
            }
            Position::AfterOsc => case.mid_before = b"\x1b]9;9;C:\\Users\x1b\\".to_vec(),
            Position::ScrollAfterLf => {
                case.lead = b"\x1b[24;1H".to_vec();
                case.mid_before = b"\r\n".to_vec();
            }
            Position::ScrollBeforeLf => {
                case.lead = b"\x1b[24;1H".to_vec();
                case.mid_after = b"\r\n".to_vec();
            }
            Position::ScrollRegion => {
                case.lead = b"\x1b[5;10r\x1b[10;1H".to_vec();
                case.mid_before = b"\r\n".to_vec();
                case.trail = b"\r\n\x1b[r".to_vec();
            }
            Position::AfterAltScreen => {
                case.lead = b"\x1b[?1049hFULL SCREEN".to_vec();
                case.mid_before = b"\x1b[?1049l".to_vec();
            }
        }
        case.pattern = match (self.pauses(), own_write) {
            (true, true) => Pattern::Pause(200),
            (true, false) => Pattern::OnePause(200),
            (false, true) => Pattern::Own,
            (false, false) => Pattern::One,
        };
        case
    }
}

/// Every form and size at every position, written in one console write per case and with the
/// marker in a console write of its own. One fixture run per form, size, and write pattern.
fn positions(which: Which, api: &ConptyApi) {
    let mut tables = String::new();
    let mut details = String::new();
    let mut summary: Vec<(String, Outcome)> = Vec::new();
    for own_write in [false, true] {
        let title = if own_write { "marker in a write of its own" } else { "one write per case" };
        tables.push_str(&format!("\n**{} — {title}**\n\n", which.name()));
        let header: Vec<String> = std::iter::once("form / payload".to_owned())
            .chain(POSITIONS.iter().map(|p| p.label().to_owned()))
            .collect();
        tables.push_str(&row(&header));
        tables.push_str(&row(&vec!["---".to_owned(); header.len()]));
        for form in FORMS {
            for &size in form.sizes {
                let cases: Vec<Case> = POSITIONS
                    .iter()
                    .enumerate()
                    .map(|(i, position)| {
                        let (seq, key) = marker(form, size);
                        position.case(format!("p{i:02}"), &seq, &key, own_write)
                    })
                    .collect();
                let (seen, _out, _) = run_cases(api, &cases, 30);
                let mut cells = vec![format!("{} {size} B", form.id)];
                for (case, seen) in cases.iter().zip(&seen) {
                    cells.push(seen.outcome.kind().to_owned());
                    let label = format!("{} {size} B, {}, {title}", form.id, case.label);
                    if seen.outcome != Outcome::Intact {
                        details.push_str(&format!("- {label}: {}\n", seen.outcome.cell()));
                    }
                    if case.label == Position::EndOfOutput.label()
                        || case.label == Position::PartialLine.label()
                    {
                        details.push_str(&format!("- {label}, timing: {}\n", timing(seen)));
                    }
                    summary.push((label, seen.outcome.clone()));
                }
                tables.push_str(&row(&cells));
            }
        }
    }
    record(which, "markers-positions", &format!("{tables}\n{details}"));
    crate::harness::assert_no_hosts_left();
    check(which, "marker positions", &summary);
}
both_builds!(positions_by_form, super::positions);

/// The cut points of a form's marker that a program's write boundaries can fall on.
fn cuts(form: &Form, size: usize) -> Vec<(String, Pattern)> {
    let len = form.open.len() + size + form.close.len();
    let mut cuts = vec![
        ("after the first byte".to_owned(), Pattern::Cut(1)),
        ("inside the number".to_owned(), Pattern::Cut(form.open.len() - 3)),
        ("after the introducer".to_owned(), Pattern::Cut(form.open.len())),
        ("mid-payload".to_owned(), Pattern::Cut(form.open.len() + size / 2)),
        ("before the terminator".to_owned(), Pattern::Cut(len - form.close.len())),
    ];
    if form.open.first() == Some(&0x1b) {
        cuts.insert(1, ("after ESC + introducer".to_owned(), Pattern::Cut(2)));
    }
    if form.close.len() == 2 {
        cuts.push(("inside the terminator".to_owned(), Pattern::Cut(len - 1)));
    }
    cuts.push((
        "mid-payload, 300 ms pause".to_owned(),
        Pattern::CutDelay(form.open.len() + size / 2, 300),
    ));
    cuts.push(("one byte per write".to_owned(), Pattern::Bytes));
    cuts.push(("7-byte writes".to_owned(), Pattern::Chunks(7)));
    cuts.push(("256-byte writes".to_owned(), Pattern::Chunks(256)));
    cuts
}

/// Every form and size, mid-line, with the marker cut across console writes at every
/// boundary a program can produce (spec §5.2: programs flush at arbitrary points; .NET's
/// console stream, for one, writes in pieces of its buffer size).
fn cut_points(which: Which, api: &ConptyApi) {
    let mut text = String::new();
    let mut details = String::new();
    let mut summary: Vec<(String, Outcome)> = Vec::new();
    for form in FORMS {
        for &size in form.sizes {
            let cuts = cuts(form, size);
            let cases: Vec<Case> = cuts
                .iter()
                .enumerate()
                .map(|(i, (label, pattern))| {
                    let (seq, key) = marker(form, size);
                    let mut case = Position::MidLine.case(format!("c{i:02}"), &seq, &key, false);
                    case.label = label.clone();
                    case.pattern = *pattern;
                    case
                })
                .collect();
            let (seen, _out, _) = run_cases(api, &cases, 30);
            let mut kinds = Vec::new();
            for (case, seen) in cases.iter().zip(&seen) {
                kinds.push(format!("{}: {}", case.label, seen.outcome.kind()));
                let label = format!("{} {size} B, {}", form.id, case.label);
                if seen.outcome != Outcome::Intact {
                    details.push_str(&format!("- {label}: {}\n", seen.outcome.cell()));
                }
                summary.push((label, seen.outcome.clone()));
            }
            text.push_str(&format!("- {} {size} B — {}\n", form.id, kinds.join("; ")));
        }
    }
    record(which, "markers-cuts", &format!("{text}\n{details}"));
    crate::harness::assert_no_hosts_left();
    check(which, "marker cut points", &summary);
}
both_builds!(cut_points_by_form, super::cut_points);

/// A marker cut in two with a pause between the writes, during which the terminal is resized:
/// does the build forward the first half before the second is written, and does anything the
/// build emits on its own (the cursor-position request after a resize) land inside the marker?
fn host_output_inside_a_split_marker(which: Which, api: &ConptyApi) {
    let mut text = String::new();
    let mut summary = Vec::new();
    for form in [&FORMS[0], &FORMS[1], &FORMS[2], &FORMS[3]] {
        let (seq, key) = marker(form, 1024);
        let mut case = Position::MidLine.case("g0".to_owned(), &seq, &key, false);
        let cut = form.open.len() + 512;
        case.pattern = Pattern::CutDelay(cut, 1500);
        let mut script = crate::harness::Script::new();
        case.script(&mut script);
        script.write(b"<<END>>\r\n");
        let mut run = spawn(api, &script, 80, 24);
        let a_at = run.cap.expect(&case.a());
        std::thread::sleep(Duration::from_millis(300));
        let before_resize = run.cap.snapshot();
        let first_half = &seq[..cut];
        let forwarded = &before_resize[a_at + case.a().len()..];
        let forwarded_desc = if forwarded == first_half {
            "exactly the first half".to_owned()
        } else if forwarded.is_empty() {
            "nothing".to_owned()
        } else {
            format!("{} bytes: `{}`", forwarded.len(), brief(forwarded, 60))
        };
        run.session.resize(100, 30).expect("resize");
        // Answer a cursor-position request, as a terminal does, so that the resize completes.
        const CPR: &[u8] = b"\x1b[6n";
        let asked = run.cap.wait_for_from(CPR, before_resize.len(), Duration::from_millis(400));
        if asked.is_some() {
            run.input.write_all(b"\x1b[1;1R").expect("answer the cursor-position request");
        }
        std::thread::sleep(Duration::from_millis(300));
        let during = run.cap.snapshot()[before_resize.len()..].to_vec();
        run.cap.wait_for(b"<<END>>", TIMEOUT);
        run.cap.settle(Duration::from_millis(700), Duration::from_secs(3));
        let out = run.cap.snapshot();
        let seen = classify(&run.cap, &out, &case);
        // Where the build's own cursor-position request went, if it sent one at all.
        let b_end = find(&out, &case.b()).map_or(out.len(), |at| at + case.b().len());
        let cpr = match find(&out[before_resize.len()..], CPR) {
            None => "never sent".to_owned(),
            Some(rel) if before_resize.len() + rel >= b_end => format!(
                "sent after the marker was complete ({} bytes after it)",
                before_resize.len() + rel - b_end
            ),
            Some(_) => "sent while the marker was open".to_owned(),
        };
        drop(run);
        text.push_str(&format!(
            "- {} 1024 B, cut after byte {cut} with a 1500 ms pause, resized to 100x30 300 ms \
             after the first half arrived. Forwarded before the second write: \
             {forwarded_desc}. Emitted during the rest of the pause: `{}`. Cursor-position \
             request: {cpr}{}. Outcome: {}\n",
            form.id,
            brief(&during, 200),
            if asked.is_some() { " (answered)" } else { "" },
            seen.outcome.cell(),
        ));
        summary.push((format!("{} split with a resize in the pause", form.id), seen.outcome));
    }
    record(which, "markers-host-output-in-gap", &text);
    check(which, "host output inside a split marker", &summary);
}
both_builds!(split_marker_with_resize, super::host_output_inside_a_split_marker);

/// Which payload bytes survive: every printable ASCII character, and UTF-8 text.
fn payload_alphabet(which: Which, api: &ConptyApi) {
    let ascii: Vec<u8> = (0x20u8..=0x7e).collect();
    let utf8 = "\u{e9}\u{2713}\u{65e5}\u{672c}\u{1f680}".as_bytes().to_vec();
    let mut text = String::new();
    let mut summary = Vec::new();
    for form in &FORMS[..5] {
        let mut cases = Vec::new();
        for (name, alphabet) in [("ascii", &ascii), ("utf8", &utf8)] {
            for size in [64usize, 4096] {
                let nonce = format!("n{:06x};", unique()).into_bytes();
                let mut payload = nonce.clone();
                let mut i = 0;
                while payload.len() < size {
                    payload.push(alphabet[i % alphabet.len()]);
                    i += 1;
                }
                // Keep UTF-8 whole: cut at a character boundary at or below `size`.
                while payload.len() > size || std::str::from_utf8(&payload).is_err() {
                    payload.pop();
                }
                let seq = [form.open, &payload, form.close].concat();
                let mut case = Position::MidLine.case(
                    format!("a{}", cases.len()),
                    &seq,
                    &nonce[..nonce.len() - 1],
                    false,
                );
                case.label = format!("{name} {size} B");
                cases.push(case);
            }
        }
        // Under the UTF-8 code pages (spec §5.8 MUST 4), and under the console's default (the
        // OEM code page), which a session has until something attached to it changes it.
        for (pages, prelude) in [("code page 65001", UTF8), ("default code page", &[][..])] {
            let cases: Vec<Case> = cases
                .iter()
                .map(|case| {
                    let (seq, key) = (case.seq.clone(), case.key.clone());
                    let mut fresh = case.clone();
                    // A fresh nonce per run keeps the key unique within the process.
                    let nonce = format!("n{:06x}", unique()).into_bytes();
                    fresh.seq = replace(&seq, &key, &nonce);
                    fresh.key = nonce;
                    fresh
                })
                .collect();
            let (seen, _, _) = run_cases_with(api, prelude, &cases, 30);
            for (case, seen) in cases.iter().zip(&seen) {
                let label = format!("{} {}, {pages}", form.id, case.label);
                text.push_str(&format!("- {label}: {}\n", seen.outcome.cell()));
                summary.push((label, seen.outcome.clone()));
            }
        }
    }
    record(which, "markers-alphabet", &text);
    check(which, "marker payload alphabet", &summary);
}
both_builds!(alphabet, super::payload_alphabet);

/// `bytes` with the first occurrence of `from` replaced by `to`.
fn replace(bytes: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    match find(bytes, from) {
        Some(at) => [&bytes[..at], to, &bytes[at + from.len()..]].concat(),
        None => bytes.to_vec(),
    }
}

/// Fails if an observed outcome differs from the recorded finding for this build.
fn check(which: Which, what: &str, summary: &[(String, Outcome)]) {
    let surprises: Vec<String> = summary
        .iter()
        .filter(|(label, outcome)| !crate::findings::marker_expected(which, label, outcome))
        .map(|(label, outcome)| format!("{label}: {}", outcome.cell()))
        .collect();
    if which == Which::Inbox && !crate::harness::inbox_findings_apply(what) {
        return;
    }
    assert!(
        surprises.is_empty(),
        "{} build, {what}: differs from the recorded findings (docs/progress/spikes/E1.md):\n{}",
        which.name(),
        surprises.join("\n")
    );
}

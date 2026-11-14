//! Brief items 1–3: which sequences arrive intact and in byte order, order under load, and
//! what ConPTY emits on its own (spec §5.3 MUSTs 2 and 3).

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use console_pty::conpty::ConptyApi;

use crate::common::{
    TIMEOUT, Which, both_builds, find, fixture, inbox_findings_apply, measure, ms, printable,
    spawn_fixture,
};

const BEFORE: &[u8] = b"<<B>>";
const AFTER: &[u8] = b"<<A>>";
const ST: &[u8] = b"\x1b\\";
const BEL: &[u8] = b"\x07";

/// What happened to a sequence written between two text markers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// The output contains `BEFORE + sequence + AFTER` with nothing else in between.
    Exact,
    /// The sequence arrived byte-identical between its markers, with other bytes around it.
    Intact,
    /// The sequence arrived byte-identical, but **ahead of** the text written before it.
    Early,
    /// The sequence arrived byte-identical, but after the text written after it.
    Late,
    /// The sequence did not arrive byte-identical anywhere (dropped or rewritten).
    Lost,
    /// A marker itself did not arrive: the build swallowed text next to the sequence.
    MarkerLost,
}
use Outcome::{Early, Exact, Intact, Late, Lost, MarkerLost};

struct Case {
    id: &'static str,
    seq: Vec<u8>,
}

fn case(id: &'static str, parts: &[&[u8]]) -> Case {
    Case { id, seq: parts.concat() }
}

/// The sequences of brief item 1. OSC strings are tested with both terminators.
fn cases() -> Vec<Case> {
    let private_2k = [b"\x1b]7717;console;cmd=".as_slice(), &[b'Q'; 2048]].concat();
    let kitty_4k = [b"\x1b_Gf=100,m=1,i=32;".as_slice(), &[b'A'; 4096]].concat();
    vec![
        // OSC 133: shell-integration marks (spec §5.4).
        case("osc133-A-st", &[b"\x1b]133;A", ST]),
        case("osc133-A-bel", &[b"\x1b]133;A", BEL]),
        case("osc133-B-st", &[b"\x1b]133;B", ST]),
        case("osc133-B-bel", &[b"\x1b]133;B", BEL]),
        case("osc133-C-st", &[b"\x1b]133;C", ST]),
        case("osc133-C-bel", &[b"\x1b]133;C", BEL]),
        case("osc133-D0-st", &[b"\x1b]133;D;0", ST]),
        case("osc133-D0-bel", &[b"\x1b]133;D;0", BEL]),
        case("osc133-D1-st", &[b"\x1b]133;D;1", ST]),
        case("osc133-D1-bel", &[b"\x1b]133;D;1", BEL]),
        // Working directory: OSC 7, and OSC 9;9 for cmd and PowerShell (spec §6.6).
        case("osc7-st", &[b"\x1b]7;file://localhost/C:/Users/dev/project", ST]),
        case("osc7-bel", &[b"\x1b]7;file://localhost/C:/Users/dev/project", BEL]),
        case("osc9;9-st", &[b"\x1b]9;9;C:\\Users\\dev\\project", ST]),
        case("osc9;9-bel", &[b"\x1b]9;9;C:\\Users\\dev\\project", BEL]),
        // Hyperlinks.
        case("osc8-open-st", &[b"\x1b]8;id=k1;https://example.com/a", ST]),
        case("osc8-open-bel", &[b"\x1b]8;id=k1;https://example.com/a", BEL]),
        case("osc8-close-st", &[b"\x1b]8;;", ST]),
        case("osc8-close-bel", &[b"\x1b]8;;", BEL]),
        // Window title.
        case("osc0-title-st", &[b"\x1b]0;title-zero", ST]),
        case("osc0-title-bel", &[b"\x1b]0;title-zero", BEL]),
        case("osc2-title-st", &[b"\x1b]2;title-two", ST]),
        case("osc2-title-bel", &[b"\x1b]2;title-two", BEL]),
        // Clipboard.
        case("osc52-st", &[b"\x1b]52;c;aGVsbG8=", ST]),
        case("osc52-bel", &[b"\x1b]52;c;aGVsbG8=", BEL]),
        // An unregistered OSC number, standing in for the Console-private OSC (spec §5.4),
        // short and with a 2 KiB payload (a long command line).
        case("osc-private-st", &[b"\x1b]7717;console;cmd=bHM=;pid=1234", ST]),
        case("osc-private-bel", &[b"\x1b]7717;console;cmd=bHM=;pid=1234", BEL]),
        case("osc-private-2k-st", &[&private_2k, ST]),
        // kitty graphics (APC), a 1x1 image and a 4 KiB chunk.
        case("apc-kitty", &[b"\x1b_Gf=24,s=1,v=1,a=T,i=31;AAAA", ST]),
        case("apc-kitty-4k", &[&kitty_4k, ST]),
        // DCS strings: XTGETTCAP and an unregistered one.
        case("dcs-xtgettcap", &[b"\x1bP+q544e", ST]),
        case("dcs-private", &[b"\x1bP77;1+zconsole-payload", ST]),
        // DEC private modes: synchronized output, bracketed paste, alternate screen.
        case("dec2026-h", &[b"\x1b[?2026h"]),
        case("dec2026-l", &[b"\x1b[?2026l"]),
        case("dec2004-h", &[b"\x1b[?2004h"]),
        case("dec1049-h", &[b"\x1b[?1049h"]),
        case("dec1049-l", &[b"\x1b[?1049l"]),
        // kitty keyboard protocol: push flags, and the query.
        case("kitty-kbd-push", &[b"\x1b[>1u"]),
        case("kitty-kbd-query", &[b"\x1b[?u"]),
        // 24-bit colour.
        case("sgr-truecolor", &[b"\x1b[38;2;10;20;30m"]),
        // Not escape sequences, but part of "byte order": line breaks and non-ASCII text.
        case("text-crlf", &[b"\r\n"]),
        case("text-lf", &[b"\n"]),
        case("text-utf8", &["h\u{e9}llo \u{2713} \u{65e5}\u{672c} \u{1f680}".as_bytes()]),
    ]
}

/// What each build does to each sequence when the program writes marker, sequence, and marker
/// with **one** console write, **as measured on Windows 10 22H2 (build 19045)**.
/// This is the record of findings, not a wish list: see ADR-015 for what follows from it.
///
/// Each entry lists the outcomes that count as "the recorded behaviour"; all but one have
/// exactly one.
fn expected_one_write(which: Which, id: &str) -> &'static [Outcome] {
    match which {
        // The pinned build forwards everything at its exact position. The one translation is
        // the console's own line-feed rule: a bare LF also returns the carriage (`CR LF`).
        Which::Pinned => match id {
            "text-lf" => &[Intact],
            _ => &[Exact],
        },
        // The in-box console host of build 19045 renders text from its screen buffer in
        // frames, but forwards sequences it does not know immediately. They therefore
        // overtake the text written before them.
        Which::Inbox => match id {
            // Understood and re-rendered identically, in place.
            "sgr-truecolor" | "text-crlf" | "text-utf8" => &[Exact],
            "text-lf" => &[Intact],
            // Titles are re-emitted by the host's own renderer as `OSC 0 ; title BEL`,
            // whatever the program wrote, at a position unrelated to the surrounding text.
            "osc0-title-bel" => &[Early, Late],
            "osc0-title-st" | "osc2-title-st" | "osc2-title-bel" => &[Lost],
            // APC and DCS are not understood: the payload is printed as text.
            "apc-kitty" | "apc-kitty-4k" | "dcs-xtgettcap" | "dcs-private" => &[Lost],
            // Entering the alternate screen discards the text written just before it;
            // leaving it (when not in it) emits nothing.
            "dec1049-h" => &[MarkerLost],
            "dec1049-l" => &[Lost],
            _ => &[Early],
        },
    }
}

/// The same, when the sequence is cut in half across two console writes.
fn expected_split(which: Which, id: &str) -> &'static [Outcome] {
    match which {
        // A line feed that starts a write gets a carriage return in front of it, even right
        // after the program's own carriage return: `CR | LF` arrives as `CR CR LF`.
        Which::Pinned => match id {
            "text-lf" | "text-crlf" => &[Intact],
            _ => &[Exact],
        },
        // The in-box host only forwards an unknown sequence that arrives in a single write.
        // Split across two writes, it is dropped.
        Which::Inbox => match id {
            "sgr-truecolor" | "text-crlf" | "text-utf8" => &[Exact],
            "text-lf" => &[Intact],
            "osc0-title-bel" => &[Early, Late],
            // Entering the alternate screen discards main-screen text that has not been
            // painted yet. Normally both writes fall into one frame, and the first marker is
            // lost with it (`MarkerLost`). When the host paints a frame between the two
            // writes, the first marker is already out: both markers arrive, and the sequence
            // itself is still not forwarded (`Lost`).
            //
            // Seen in WP M1-07 round 2 (build 19045): once in 50 runs of this test, in a run
            // of the whole `console-pty` suite while six synthetic busy threads were running
            // (1 of 10 such runs; 0 of 20 runs of the matrix tests alone without them). In
            // that run the second marker took 939 ms to arrive; the output was
            // `…\e[?25h<<B>>\e[25l\e[H<<A>>\e[K\r\n…`. This test had failed before, once in
            // five gate runs on a machine busy with other builds only; that message was not
            // kept, so it is likely, not certain, that it was this case.
            "dec1049-h" => &[MarkerLost, Lost],
            _ => &[Lost],
        },
    }
}

struct Observation {
    outcome: Outcome,
    /// The bytes between the two markers (empty if a marker is missing).
    between: Vec<u8>,
    /// Everything the session emitted.
    all: Vec<u8>,
    /// When things happened, for the message of an unexpected outcome.
    timing: String,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Writes `BEFORE + seq + AFTER` from the fixture and classifies what comes out. With
/// `split`, the sequence is cut in half across two `WriteFile` calls.
fn observe(api: &ConptyApi, seq: &[u8], split: bool) -> Observation {
    let writes: Vec<String> = if split {
        let (head, tail) = seq.split_at(seq.len() / 2);
        vec![hex(&[BEFORE, head].concat()), hex(&[tail, AFTER].concat())]
    } else {
        vec![hex(&[BEFORE, seq, AFTER].concat())]
    };
    let mut args = vec!["write"];
    args.extend(writes.iter().map(String::as_str));
    let started = Instant::now();
    let pty = spawn_fixture(api, &args);

    let arrived = pty.cap.wait_for(AFTER, TIMEOUT).is_some();
    let marker_after = started.elapsed();
    let bytes_at_marker = pty.cap.snapshot().len();
    // Give a late or displaced copy of the sequence the chance to show up.
    pty.cap.settle(Duration::from_millis(150), Duration::from_secs(2));
    let all = pty.cap.snapshot();
    let timing = format!(
        "second marker arrived: {arrived}, after {}; {bytes_at_marker} bytes by then, {} bytes \
         after settling for {}; child exit code: {:?}",
        ms(marker_after),
        all.len(),
        ms(started.elapsed() - marker_after),
        pty.session.try_wait().ok().flatten(),
    );
    drop(pty);

    let (Some(before_at), true) = (find(&all, BEFORE), arrived) else {
        return Observation { outcome: MarkerLost, between: Vec::new(), all, timing };
    };
    let between_start = before_at + BEFORE.len();
    let Some(after_at) = find(&all[between_start..], AFTER).map(|at| between_start + at) else {
        return Observation { outcome: MarkerLost, between: Vec::new(), all, timing };
    };
    let between = all[between_start..after_at].to_vec();
    let outcome = if between == seq {
        Exact
    } else if find(&between, seq).is_some() {
        Intact
    } else if find(&all[..before_at], seq).is_some() {
        Early
    } else if find(&all[after_at..], seq).is_some() {
        Late
    } else {
        Lost
    };
    Observation { outcome, between, all, timing }
}

/// Shortens long payloads so the report table stays readable.
fn brief(bytes: &[u8]) -> String {
    let text = printable(bytes);
    if text.len() <= 72 {
        return text;
    }
    format!("{}…({} bytes)…{}", &text[..40], bytes.len(), &text[text.len() - 12..])
}

fn run_matrix(
    which: Which,
    api: &ConptyApi,
    split: bool,
    expected: fn(Which, &str) -> &'static [Outcome],
    key: &str,
) {
    let mut table = String::from(
        "| id | sequence | outcome | bytes between the markers |\n|---|---|---|---|\n",
    );
    let mut surprises = Vec::new();
    for case in cases() {
        let seen = observe(api, &case.seq, split);
        let between = if seen.outcome == Exact {
            "(the sequence)".to_owned()
        } else {
            format!("`{}`", brief(&seen.between))
        };
        table.push_str(&format!(
            "| {} | `{}` | {:?} | {between} |\n",
            case.id,
            brief(&case.seq),
            seen.outcome
        ));
        let expected = expected(which, case.id);
        if !expected.contains(&seen.outcome) {
            // Everything needed to tell a nondeterministic console host from a test that
            // looked too early: the complete output and when it arrived.
            surprises.push(format!(
                "{}: recorded {expected:?}, observed {:?}\n    {}\n    whole output ({} bytes): {}",
                case.id,
                seen.outcome,
                seen.timing,
                seen.all.len(),
                printable(&seen.all)
            ));
        }
    }
    measure(which, key, &table);
    if which == Which::Inbox && !inbox_findings_apply("the in-box passthrough table") {
        return;
    }
    assert!(
        surprises.is_empty(),
        "{} build: behaviour differs from the recorded findings (if this is a new ConPTY or \
         Windows build, update the tables here and ADR-015):\n{}\n\n{table}",
        which.name(),
        surprises.join("\n")
    );
}

/// Brief item 1: marker, sequence, marker in one console write.
fn passthrough_matrix(which: Which, api: &ConptyApi) {
    run_matrix(which, api, false, expected_one_write, "passthrough-matrix");
}
both_builds!(matrix, super::passthrough_matrix);

/// The same with the sequence cut in half across two console writes: programs flush at
/// arbitrary points, so a build must not treat the two cases differently.
fn passthrough_matrix_split(which: Which, api: &ConptyApi) {
    run_matrix(which, api, true, expected_split, "passthrough-split");
}
both_builds!(split, super::passthrough_matrix_split);

const LOAD_LINES: usize = 10_000;

/// Must match `line_text` in the fixture.
fn line_text(i: usize) -> String {
    format!("line {i:05} the quick brown fox jumps over the dog")
}

struct Marker {
    start: usize,
    end: usize,
    payload: Vec<u8>,
}

/// Every OSC 133 string in `out`, in stream order.
fn osc133_markers(out: &[u8]) -> Vec<Marker> {
    const INTRO: &[u8] = b"\x1b]133;";
    let mut markers = Vec::new();
    let mut pos = 0;
    while let Some(at) = find(&out[pos..], INTRO) {
        let start = pos + at;
        let body = start + INTRO.len();
        let Some(len) = out[body..].iter().position(|&b| b == 0x1b || b == 0x07) else { break };
        let terminator = body + len;
        let end = (terminator + if out[terminator] == 0x07 { 1 } else { 2 }).min(out.len());
        markers.push(Marker { start, end, payload: out[body..terminator].to_vec() });
        pos = end;
    }
    markers
}

/// What the stream of the `lines` fixture command looks like after a build.
#[derive(Debug, PartialEq, Eq)]
struct LoadReport {
    /// OSC 133 strings found (written: two per line).
    markers: usize,
    /// The markers are exactly `A;aid=0, D;0;aid=0, A;aid=1, …` in that order.
    markers_in_order: bool,
    /// Lines whose text sits byte-exactly between its `A` and its `D` marker.
    exact_lines: usize,
    /// What separates a `D` marker from the next `A` marker, with counts (only when the
    /// markers are complete and in order).
    gaps: BTreeMap<String, usize>,
    /// Occurrences of `line NNNNN ` in the stream.
    text_lines: usize,
}

fn analyze_load(out: &[u8]) -> LoadReport {
    let markers = osc133_markers(out);
    let expected: Vec<Vec<u8>> = (0..LOAD_LINES)
        .flat_map(|i| {
            [format!("A;aid={i}").into_bytes(), format!("D;{};aid={i}", i % 256).into_bytes()]
        })
        .collect();
    let markers_in_order = markers.len() == expected.len()
        && markers.iter().zip(&expected).all(|(marker, payload)| marker.payload == *payload);

    let mut exact_lines = 0;
    let mut gaps = BTreeMap::new();
    if markers_in_order {
        for (i, pair) in markers.chunks(2).enumerate() {
            if out[pair[0].end..pair[1].start] == *line_text(i).as_bytes() {
                exact_lines += 1;
            }
            if let Some(next) = markers.get(2 * i + 2) {
                *gaps.entry(brief(&out[pair[1].end..next.start])).or_insert(0) += 1;
            }
        }
    }

    let (mut text_lines, mut pos) = (0, 0);
    while let Some(at) = find(&out[pos..], b"line ") {
        pos += at + 5;
        let is_line = out
            .get(pos..pos + 6)
            .is_some_and(|field| field[..5].iter().all(u8::is_ascii_digit) && field[5] == b' ');
        text_lines += usize::from(is_line);
    }
    LoadReport { markers: markers.len(), markers_in_order, exact_lines, gaps, text_lines }
}

/// Runs the 10,000-line flood with `chunk` bytes per console write (0 = one write per line)
/// and returns the analysis of what arrived.
fn run_load(which: Which, api: &ConptyApi, chunk: usize, key: &str) -> LoadReport {
    let started = Instant::now();
    let lines = LOAD_LINES.to_string();
    let chunk = chunk.to_string();
    let pty = spawn_fixture(api, &["lines", &lines, &chunk]);
    assert!(
        pty.cap.wait_for(b"<<LINES-END>>", Duration::from_secs(90)).is_some(),
        "the end of the flood did not arrive; output: {}",
        brief(&pty.cap.snapshot())
    );
    let elapsed = started.elapsed();
    pty.cap.settle(Duration::from_millis(200), Duration::from_secs(2));
    let out = pty.cap.snapshot();
    drop(pty);
    let report = analyze_load(&out);

    let mut summary = format!(
        "markers {} of {}, in order: {}, lines with their text exactly between their markers: \
         {} of {LOAD_LINES}, text lines: {}, {} bytes out, {}\n",
        report.markers,
        2 * LOAD_LINES,
        report.markers_in_order,
        report.exact_lines,
        report.text_lines,
        out.len(),
        ms(elapsed)
    );
    let mut gaps: Vec<_> = report.gaps.iter().collect();
    gaps.sort_by(|a, b| b.1.cmp(a.1));
    summary.push_str(&format!("distinct gaps between a D marker and the next A: {}\n", gaps.len()));
    for (gap, count) in gaps.iter().take(6) {
        summary.push_str(&format!("  {count} x `{gap}`\n"));
    }
    summary.push_str(&format!("stream start: {}\n", printable(&out[..out.len().min(1500)])));
    measure(which, key, &summary);
    report
}

/// The ideal of brief item 2: every marker, in order, with the line's text exactly between
/// its two markers and nothing but the line break between lines.
fn perfect_load_report() -> LoadReport {
    LoadReport {
        markers: 2 * LOAD_LINES,
        markers_in_order: true,
        exact_lines: LOAD_LINES,
        gaps: BTreeMap::from([("\\r\\n".to_owned(), LOAD_LINES - 1)]),
        text_lines: LOAD_LINES,
    }
}

/// Brief item 2, one console write per line.
fn order_under_load(which: Which, api: &ConptyApi) {
    let report = run_load(which, api, 0, "order-under-load");
    match which {
        Which::Pinned => assert_eq!(report, perfect_load_report()),
        Which::Inbox if !inbox_findings_apply("in-box marker order under load") => {}
        Which::Inbox => {
            // Finding: every marker arrives and the markers keep their order, but not one
            // sits at its line boundary — text is rendered in frames and the markers
            // overtake it.
            assert_eq!(report.markers, 2 * LOAD_LINES, "{report:?}");
            assert!(report.markers_in_order, "{report:?}");
            assert_eq!(report.exact_lines, 0, "{report:?}");
        }
    }
}
both_builds!(load_per_line_writes, super::order_under_load);

/// Brief item 2 with 4096-byte console writes, so that writes end in the middle of markers.
fn order_under_load_chunked(which: Which, api: &ConptyApi) {
    let report = run_load(which, api, 4096, "order-under-load-chunked");
    match which {
        Which::Pinned => {
            // Everything is in place. The only difference from the ideal: a line feed that
            // happens to be the first byte of a write comes out as CR LF (see `text-lf`).
            let lone_lf_gaps = report.gaps.get("\\r\\r\\n").copied().unwrap_or(0);
            let mut ideal = perfect_load_report();
            if lone_lf_gaps > 0 {
                ideal.gaps = BTreeMap::from([
                    ("\\r\\n".to_owned(), LOAD_LINES - 1 - lone_lf_gaps),
                    ("\\r\\r\\n".to_owned(), lone_lf_gaps),
                ]);
            }
            assert_eq!(report, ideal);
        }
        Which::Inbox if !inbox_findings_apply("in-box marker loss under load") => {}
        Which::Inbox => {
            // Finding: markers cut by a write boundary are dropped, so markers are missing.
            assert!(report.markers < 2 * LOAD_LINES, "{report:?}");
            assert!(!report.markers_in_order, "{report:?}");
        }
    }
}
both_builds!(load_chunked_writes, super::order_under_load_chunked);

/// Brief item 3 (spec §5.3 MUST 3): what a build emits on its own. Two readings: with a child
/// that never touches its console, and everything that precedes the child's first byte.
fn startup_noise(which: Which, api: &ConptyApi) {
    let idle = spawn_fixture(api, &["idle"]);
    // What the pinned host must write is waited for with the suite's timeout: on a machine
    // without a free core it has taken longer than the quiet period below to start up (seen
    // once in 60 runs under synthetic load, WP M1-07 round 2). "And nothing more", like the
    // in-box host's "nothing at all", can only be a quiet period.
    if which == Which::Pinned {
        idle.cap.wait_for(console_pty::pin::STARTUP_NOISE, TIMEOUT);
    }
    idle.cap.settle(Duration::from_millis(700), Duration::from_secs(5));
    let idle_noise = idle.cap.snapshot();
    drop(idle);

    let writer = spawn_fixture(api, &["write", &hex(b"<<FIRST>>")]);
    let first = writer.cap.expect("<<FIRST>>");
    // Whatever the host still has to say right after the child's first bytes is kept too,
    // for the message of an unexpected reading.
    writer.cap.settle(Duration::from_millis(150), Duration::from_secs(2));
    let whole = writer.cap.snapshot();
    let before_first = whole[..first].to_vec();
    drop(writer);

    measure(
        which,
        "startup-noise",
        &format!(
            "idle child: `{}`\nbefore the child's first byte: `{}`",
            printable(&idle_noise),
            printable(&before_first)
        ),
    );
    match which {
        Which::Pinned => {
            // XTWINOPS 1 (de-iconify), DA1 query, focus reporting on, win32-input-mode on.
            // All of it is sent at creation, before the child runs.
            let noise = "\\e[1t\\e[c\\e[?1004h\\e[?9001h";
            assert_eq!(printable(&idle_noise), noise);
            assert_eq!(printable(&before_first), noise);
        }
        Which::Inbox if !inbox_findings_apply("the in-box start-up output") => {}
        Which::Inbox => {
            // Nothing until the first frame is painted; then: clear screen, reset attributes,
            // home, the program's path as window title, show cursor.
            assert_eq!(printable(&idle_noise), "");
            let title = fixture().display().to_string();
            let cleared = "\x1b[2J\x1b[m\x1b[H";
            let frame = format!("{cleared}\x1b]0;{title}\x07\x1b[?25h");
            // A second reading, from the same cause as `dec1049-h` in `expected_split`: the
            // host's frames do not line up with the program's writes. The title and the
            // cursor are then not out yet when the child's first bytes arrive, and only the
            // clearing precedes them.
            //
            // Seen in WP M1-07 round 2 (build 19045) under synthetic load only: in 2 of 12
            // runs of the whole suite while six synthetic busy threads were running; in 0 of
            // 16 further such runs, 0 of 60 runs of this test with eighteen, and 0 of 13
            // suite runs without any. Where the title goes instead was not captured; the
            // whole output of such a run is recorded now.
            let recorded = [printable(frame.as_bytes()), printable(cleared.as_bytes())];
            if printable(&before_first) == recorded[1] {
                measure(which, "startup-noise-title-after-first-byte", &printable(&whole));
            }
            assert!(
                recorded.contains(&printable(&before_first)),
                "before the child's first byte: {}\nwhole output: {}",
                printable(&before_first),
                printable(&whole)
            );
        }
    }
}
both_builds!(startup, super::startup_noise);

/// How long the child's first byte takes to arrive when the terminal answers none of the
/// console host's startup queries. A host that waited for an answer would show up here.
fn first_output_latency(which: Which, api: &ConptyApi) {
    let started = Instant::now();
    let pty = spawn_fixture(api, &["write", &hex(b"<<FIRST>>")]);
    pty.cap.expect("<<FIRST>>");
    let latency = started.elapsed();
    drop(pty);
    measure(which, "first-output-latency-no-replies", &ms(latency));
    assert!(latency < Duration::from_secs(5), "{} build: {latency:?}", which.name());
}
both_builds!(first_output, super::first_output_latency);

//! The sequences Console handles itself or relies on (spec §5.6, §5.8 MUST 2, §15.2): OSC 7,
//! 9;9, 8, 52, 0, 2, 9, 777, 9;4; the kitty keyboard protocol's push, pop, set, and query; kitty
//! graphics; synchronized output (DEC 2026). Each is written mid-line between two text
//! sentinels: in one console write with them, in a write of its own, and cut in half.

use console_pty::conpty::ConptyApi;

use crate::harness::{Which, both_builds, record};
use crate::probe::{Case, Outcome, Pattern, row, run_cases};

const ST: &[u8] = b"\x1b\\";
const BEL: &[u8] = b"\x07";

/// `(id, sequence, key)`: the key identifies an altered copy.
type Seq = (String, Vec<u8>, Vec<u8>);

fn seq(id: &str, parts: &[&[u8]], key: &[u8]) -> Seq {
    (id.to_owned(), parts.concat(), key.to_vec())
}

/// OSC sequences, each with both terminators.
fn osc() -> Vec<Seq> {
    let clip_64k: Vec<u8> = b"QUJD".iter().copied().cycle().take(64 * 1024).collect();
    let mut all = Vec::new();
    for (term_id, term) in [("st", ST), ("bel", BEL)] {
        let t = |id: &str| format!("{id}-{term_id}");
        all.extend([
            seq(
                &t("osc7"),
                &[b"\x1b]7;file://localhost/C:/Users/dev/project", term],
                b"dev/project",
            ),
            seq(&t("osc9;9"), &[b"\x1b]9;9;C:\\Users\\dev\\project", term], b"dev\\project"),
            seq(
                &t("osc8-open-id"),
                &[b"\x1b]8;id=k1;https://example.com/a", term],
                b"example.com/a",
            ),
            seq(&t("osc8-close"), &[b"\x1b]8;;", term], b"]8;;"),
            seq(
                &t("osc8-link"),
                &[b"\x1b]8;id=k2;https://example.com/b", term, b"link text\x1b]8;;", term],
                b"example.com/b",
            ),
            seq(&t("osc52"), &[b"\x1b]52;c;aGVsbG8=", term], b"aGVsbG8="),
            seq(&t("osc52-64k"), &[b"\x1b]52;c;", &clip_64k, term], b"]52;c;QUJD"),
            seq(&t("osc0-title"), &[b"\x1b]0;title-zero", term], b"title-zero"),
            seq(&t("osc2-title"), &[b"\x1b]2;title-two", term], b"title-two"),
            seq(&t("osc9-notify"), &[b"\x1b]9;Build finished", term], b"Build finished"),
            seq(
                &t("osc777-notify"),
                &[b"\x1b]777;notify;Console;Tests passed", term],
                b"Tests passed",
            ),
            seq(&t("osc9;4-progress"), &[b"\x1b]9;4;1;42", term], b"]9;4;1;42"),
            seq(&t("osc9;4-clear"), &[b"\x1b]9;4;0;0", term], b"]9;4;0;0"),
        ]);
    }
    all
}

/// The kitty keyboard protocol's mode sequences (the replies to the query are in `input.rs`).
fn kitty_keyboard() -> Vec<Seq> {
    vec![
        seq("kkp-push-1", &[b"\x1b[>1u"], b"[>1u"),
        seq("kkp-push-31", &[b"\x1b[>31u"], b"[>31u"),
        seq("kkp-pop", &[b"\x1b[<u"], b"[<u"),
        seq("kkp-pop-2", &[b"\x1b[<2u"], b"[<2u"),
        seq("kkp-set", &[b"\x1b[=5;1u"], b"[=5;1u"),
        seq("kkp-query", &[b"\x1b[?u"], b"[?u"),
    ]
}

/// kitty graphics (APC `G`): a 1x1 image, a 4 KiB chunk, two chunks, and a query.
fn kitty_graphics() -> Vec<Seq> {
    let chunk_4k = [b"\x1b_Gf=100,m=1,i=32;".as_slice(), &[b'A'; 4096], ST].concat();
    vec![
        seq("kgp-1x1", &[b"\x1b_Gf=24,s=1,v=1,a=T,i=31;AAAA", ST], b"i=31;AAAA"),
        seq("kgp-4k-chunk", &[&chunk_4k], b"i=32;AAAA"),
        seq(
            "kgp-two-chunks",
            &[b"\x1b_Ga=T,f=24,s=1,v=2,i=34,m=1;AAAA", ST, b"\x1b_Gm=0;AAAA", ST],
            b"i=34,m=1;AAAA",
        ),
        seq("kgp-query", &[b"\x1b_Gi=33,s=1,v=1,a=q,t=d,f=24;AAAA", ST], b"i=33,s=1"),
    ]
}

/// Synchronized output (DEC mode 2026, spec §5.3).
fn synchronized_output() -> Vec<Seq> {
    vec![
        seq("dec2026-begin", &[b"\x1b[?2026h"], b"[?2026h"),
        seq("dec2026-end", &[b"\x1b[?2026l"], b"[?2026l"),
        seq(
            "dec2026-block",
            &[b"\x1b[?2026h\x1b[2;1Hframe line one\x1b[3;1Hframe line two\x1b[?2026l"],
            b"frame line one",
        ),
    ]
}

/// Runs every sequence of a group through one build: one fixture session per sequence, with
/// the three write patterns as three cases. Returns the table and the outcomes.
fn table(which: Which, api: &ConptyApi, key: &str, group: Vec<Seq>) {
    let mut text =
        row(&["sequence".into(), "one write".into(), "own write".into(), "cut in half".into()]);
    text.push_str(&row(&vec!["---".to_owned(); 4]));
    let mut details = String::new();
    let mut summary = Vec::new();
    for (id, bytes, key_bytes) in group {
        let patterns = [Pattern::One, Pattern::Own, Pattern::Cut(bytes.len() / 2)];
        let cases: Vec<Case> = patterns
            .iter()
            .enumerate()
            .map(|(i, pattern)| {
                let mut case = Case::new(format!("q{i}"), pattern.label(), &bytes);
                case.key = key_bytes.clone();
                case.trail = b"\r\n".to_vec();
                case.pattern = *pattern;
                case
            })
            .collect();
        let (seen, _, _) = run_cases(api, &cases, 50);
        let mut cells = vec![format!("{id} (`{}`)", crate::harness::brief(&bytes, 50))];
        for (case, seen) in cases.iter().zip(&seen) {
            cells.push(seen.outcome.kind().to_owned());
            if seen.outcome != Outcome::Intact {
                details.push_str(&format!("- {id}, {}: {}\n", case.label, seen.outcome.cell()));
            }
            summary.push((format!("{id}, {}", case.label), seen.outcome.clone()));
        }
        text.push_str(&row(&cells));
    }
    record(which, key, &format!("{text}\n{details}"));
    crate::harness::assert_no_hosts_left();
    let surprises: Vec<String> = summary
        .iter()
        .filter(|(label, outcome)| !crate::findings::sequence_expected(which, label, outcome))
        .map(|(label, outcome)| format!("{label}: {}", outcome.cell()))
        .collect();
    if which == Which::Inbox && !crate::harness::inbox_findings_apply(key) {
        return;
    }
    assert!(
        surprises.is_empty(),
        "{} build, {key}: differs from the recorded findings (docs/progress/spikes/E1.md):\n{}",
        which.name(),
        surprises.join("\n")
    );
}

fn osc_table(which: Which, api: &ConptyApi) {
    table(which, api, "sequences-osc", osc());
}
both_builds!(osc_sequences, super::osc_table);

fn kitty_table(which: Which, api: &ConptyApi) {
    let mut group = kitty_keyboard();
    group.extend(kitty_graphics());
    table(which, api, "sequences-kitty", group);
}
both_builds!(kitty_sequences, super::kitty_table);

fn sync_table(which: Which, api: &ConptyApi) {
    table(which, api, "sequences-dec2026", synchronized_output());
}
both_builds!(synchronized_output_sequences, super::sync_table);

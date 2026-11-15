//! Probing one sequence: the program writes text sentinel A, the sequence, and text sentinel
//! B, cut into console writes in a chosen way; the output side looks for the sequence between
//! the two sentinels (spec §5.2 "every marker takes effect at its exact byte position").

use std::time::{Duration, Instant};

use console_pty::conpty::ConptyApi;

use crate::harness::{Capture, Script, TIMEOUT, brief, find, ms, spawn};

/// One sequence in its surroundings. The program writes
/// `lead · A · mid_before · seq · mid_after · B · trail`, where A and B are unique text
/// sentinels; everything between A and B is expected to arrive exactly as written.
#[derive(Debug, Clone)]
pub struct Case {
    /// Short identifier, unique within a run; used in the sentinels.
    pub id: String,
    /// What the case is, for the table.
    pub label: String,
    pub lead: Vec<u8>,
    pub mid_before: Vec<u8>,
    pub seq: Vec<u8>,
    pub mid_after: Vec<u8>,
    pub trail: Vec<u8>,
    /// Bytes that identify this sequence even if it is altered (a nonce in its payload, or
    /// the payload itself). Empty: altered copies are not looked for.
    pub key: Vec<u8>,
    pub pattern: Pattern,
}

/// How the bytes of a case are cut into console writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pattern {
    /// Everything in one write.
    One,
    /// The sequence in a write of its own.
    Own,
    /// The sequence in a write of its own, the rest after a pause (ms): output that stops
    /// right after the sequence, as at the end of a run.
    Pause(u64),
    /// Like [`Pause`](Self::Pause), with the sequence at the end of the write before it.
    OnePause(u64),
    /// The sequence cut after byte `k`, in two writes.
    Cut(usize),
    /// The sequence cut after byte `k`, with a pause (ms) between the two writes.
    CutDelay(usize, u64),
    /// The sequence one byte per write.
    Bytes,
    /// The whole case in writes of `n` bytes.
    Chunks(usize),
}

impl Pattern {
    pub fn label(self) -> String {
        match self {
            Pattern::One => "one write".into(),
            Pattern::Own => "own write".into(),
            Pattern::Pause(ms) => format!("own write, then {ms} ms silence"),
            Pattern::OnePause(ms) => format!("one write, then {ms} ms silence"),
            Pattern::Cut(k) => format!("cut after byte {k}"),
            Pattern::CutDelay(k, ms) => format!("cut after byte {k}, {ms} ms pause"),
            Pattern::Bytes => "one byte per write".into(),
            Pattern::Chunks(n) => format!("{n}-byte writes"),
        }
    }
}

impl Case {
    pub fn new(id: impl Into<String>, label: impl Into<String>, seq: &[u8]) -> Case {
        Case {
            id: id.into(),
            label: label.into(),
            lead: Vec::new(),
            mid_before: Vec::new(),
            seq: seq.to_vec(),
            mid_after: Vec::new(),
            trail: Vec::new(),
            key: Vec::new(),
            pattern: Pattern::One,
        }
    }

    pub fn a(&self) -> Vec<u8> {
        format!("<<{}a>>", self.id).into_bytes()
    }

    pub fn b(&self) -> Vec<u8> {
        format!("<<{}b>>", self.id).into_bytes()
    }

    pub fn expected_between(&self) -> Vec<u8> {
        [&self.mid_before[..], &self.seq, &self.mid_after].concat()
    }

    /// Appends the writes and pauses of this case to `script`.
    pub fn script(&self, script: &mut Script) {
        let head = [&self.lead[..], &self.a(), &self.mid_before].concat();
        let tail = [&self.mid_after[..], &self.b(), &self.trail].concat();
        let seq = &self.seq;
        match self.pattern {
            Pattern::One => {
                script.write(&[&head[..], seq, &tail].concat());
            }
            Pattern::Own => {
                script.write(&head).write(seq).write(&tail);
            }
            Pattern::Pause(ms) => {
                script.write(&head).write(seq).sleep(ms).write(&tail);
            }
            Pattern::OnePause(ms) => {
                script.write(&[&head[..], seq].concat()).sleep(ms).write(&tail);
            }
            Pattern::Cut(k) => {
                script.write(&[&head[..], &seq[..k]].concat()).write(&[&seq[k..], &tail].concat());
            }
            Pattern::CutDelay(k, ms) => {
                script
                    .write(&[&head[..], &seq[..k]].concat())
                    .sleep(ms)
                    .write(&[&seq[k..], &tail].concat());
            }
            Pattern::Bytes => {
                script.write(&head).step(format!("wb:{}", crate::harness::hex(seq))).write(&tail);
            }
            Pattern::Chunks(n) => {
                let all = [&head[..], seq, &tail].concat();
                script.step(format!("wn:{n}:{}", crate::harness::hex(&all)));
            }
        }
    }
}

/// What happened to a sequence (the categories of the spike report).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Byte-identical, and exactly what was written lies between the sentinels.
    Intact,
    /// Byte-identical and between its sentinels, but the bytes around it there changed (how).
    IntactAround(String),
    /// Not byte-identical; a changed copy was found (how).
    Altered(String),
    /// Byte-identical, but ahead of the text written before it.
    Early,
    /// Byte-identical, but after the text written after it.
    Late,
    /// Not found, not even changed.
    Dropped,
    /// A sentinel did not arrive: the build lost text next to the sequence.
    TextLost(String),
}

impl Outcome {
    /// The cell text of a report table.
    pub fn cell(&self) -> String {
        match self {
            Outcome::Intact => "intact".into(),
            Outcome::IntactAround(how) => format!("intact; around it: {how}"),
            Outcome::Altered(how) => format!("altered: {how}"),
            Outcome::Early => "reordered: ahead of the text before it".into(),
            Outcome::Late => "reordered: after the text after it".into(),
            Outcome::Dropped => "dropped".into(),
            Outcome::TextLost(how) => format!("text lost: {how}"),
        }
    }

    /// One word for summaries.
    pub fn kind(&self) -> &'static str {
        match self {
            Outcome::Intact => "intact",
            Outcome::IntactAround(_) => "intact*",
            Outcome::Altered(_) => "altered",
            Outcome::Early | Outcome::Late => "reordered",
            Outcome::Dropped => "dropped",
            Outcome::TextLost(_) => "text lost",
        }
    }
}

/// What was observed for one case.
#[derive(Debug, Clone)]
pub struct Observation {
    pub outcome: Outcome,
    /// Time from sentinel A's arrival to the sequence's last byte, if both arrived.
    pub seq_after_a: Option<Duration>,
    /// Time from sentinel A's arrival to sentinel B's, if both arrived.
    pub b_after_a: Option<Duration>,
}

/// Classifies one case in the complete output `out` of its run.
pub fn classify(cap: &Capture, out: &[u8], case: &Case) -> Observation {
    let (a, b, seq) = (case.a(), case.b(), &case.seq);
    let a_at = find(out, &a);
    let b_at = a_at.and_then(|at| find(&out[at..], &b).map(|rel| at + rel));
    let since_a = |end: usize| -> Option<Duration> {
        let a_end = a_at? + a.len() - 1;
        Some(cap.arrival(end)?.saturating_duration_since(cap.arrival(a_end)?))
    };
    let b_after_a = b_at.and_then(|at| since_a(at + b.len() - 1));
    let (Some(a_at), Some(b_at)) = (a_at, b_at) else {
        let missing = match (a_at, find(out, &b)) {
            (None, None) => "both sentinels missing",
            (None, Some(_)) => "the sentinel before it is missing",
            _ => "the sentinel after it is missing",
        };
        let seq_found = if find(out, seq).is_some() { "; the sequence itself arrived" } else { "" };
        return Observation {
            outcome: Outcome::TextLost(format!("{missing}{seq_found}")),
            seq_after_a: None,
            b_after_a,
        };
    };
    let between = &out[a_at + a.len()..b_at];
    let seq_at = find(between, seq).map(|rel| a_at + a.len() + rel);
    let seq_after_a = seq_at.and_then(|at| since_a(at + seq.len() - 1));
    let outcome = if between == case.expected_between() {
        Outcome::Intact
    } else if let Some(at) = seq_at {
        let rel = at - (a_at + a.len());
        let around =
            [&between[..rel], b"\xe2\x9f\xa8SEQ\xe2\x9f\xa9", &between[rel + seq.len()..]].concat();
        Outcome::IntactAround(format!(
            "`{}` (written: `{}`)",
            brief(&around, 120),
            brief(
                &[&case.mid_before[..], b"\xe2\x9f\xa8SEQ\xe2\x9f\xa9", &case.mid_after].concat(),
                80
            )
        ))
    } else if find(&out[..a_at], seq).is_some() {
        Outcome::Early
    } else if find(&out[b_at + b.len()..], seq).is_some() {
        Outcome::Late
    } else if let Some(how) = altered(out, case, a_at, b_at) {
        Outcome::Altered(how)
    } else {
        Outcome::Dropped
    };
    Observation { outcome, seq_after_a, b_after_a }
}

/// Looks for a changed copy of the sequence by its key and describes it.
fn altered(out: &[u8], case: &Case, a_at: usize, b_at: usize) -> Option<String> {
    if case.key.is_empty() {
        return None;
    }
    let at = find(out, &case.key)?;
    let place = if at < a_at {
        "ahead of the text before it"
    } else if at > b_at {
        "after the text after it"
    } else {
        "in place"
    };
    // What arrived from a little before the key to the next sentinel or terminator.
    let start = at.saturating_sub(12);
    let end = out[at..]
        .iter()
        .position(|&byte| byte == 0x07 || byte == b'<')
        .map_or(out.len(), |rel| (at + rel + 1).min(out.len()));
    let window = &out[start..end];
    let written = case.seq.len();
    let key_count = crate::harness::find_all(out, &case.key).len();
    Some(format!(
        "{place}, `{}` ({} bytes from the key on; written {written}; key seen {key_count}x)",
        brief(window, 100),
        end - at,
    ))
}

/// The console code pages every native session runs with (spec §5.8 MUST 4): UTF-8 for input
/// and output, set by a process attached to the console before anything is written.
pub const UTF8: &[&str] = &["ocp:65001", "icp:65001"];

/// Runs `cases` in one fixture session with the UTF-8 code pages, separated by `gap_ms` of
/// silence, then `<<END>>`. Returns each case's observation, the whole output, and how long
/// the run took.
pub fn run_cases(
    api: &ConptyApi,
    cases: &[Case],
    gap_ms: u64,
) -> (Vec<Observation>, Vec<u8>, Duration) {
    run_cases_with(api, UTF8, cases, gap_ms)
}

/// [`run_cases`], with `prelude` as the first steps instead of the UTF-8 code pages.
pub fn run_cases_with(
    api: &ConptyApi,
    prelude: &[&str],
    cases: &[Case],
    gap_ms: u64,
) -> (Vec<Observation>, Vec<u8>, Duration) {
    let mut script = Script::new();
    for step in prelude {
        script.step(*step);
    }
    for (i, case) in cases.iter().enumerate() {
        if i > 0 && gap_ms > 0 {
            script.sleep(gap_ms);
        }
        case.script(&mut script);
    }
    script.write(b"<<END>>\r\n");
    let started = Instant::now();
    let run = spawn(api, &script, 80, 24);
    let ended = run.cap.wait_for(b"<<END>>", TIMEOUT);
    // Give a late or displaced copy the chance to show up.
    run.cap.settle(Duration::from_millis(200), Duration::from_secs(3));
    let out = run.cap.snapshot();
    let elapsed = started.elapsed();
    let observations = cases.iter().map(|case| classify(&run.cap, &out, case)).collect();
    drop(run);
    if ended.is_none() {
        eprintln!("NOTE: <<END>> did not arrive; output: {}", brief(&out, 4000));
    }
    (observations, out, elapsed)
}

/// A Markdown table row.
pub fn row(cells: &[String]) -> String {
    format!("| {} |\n", cells.join(" | "))
}

/// The timing note of an observation for cases that pause after the sequence.
pub fn timing(seen: &Observation) -> String {
    match (seen.seq_after_a, seen.b_after_a) {
        (Some(seq), Some(b)) => format!("sequence +{}, next text +{}", ms(seq), ms(b)),
        (None, Some(b)) => format!("next text +{}", ms(b)),
        _ => String::new(),
    }
}

/// `printable` without the backticks a table cell cannot hold.
pub fn cell_bytes(bytes: &[u8], max: usize) -> String {
    format!("`{}`", brief(bytes, max))
}

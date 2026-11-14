//! Running commands in a [`Shell`] and looking at what came back.

use console_shell::VerifiedMarker;

use crate::harness::{
    Osc, START_TIMEOUT, STEP_TIMEOUT, Seen, Shell, briefs, briefs_without_input, scan_osc,
};

/// What one typed command produced.
pub struct Ran {
    /// The verified markers from the output start up to the next input start.
    pub markers: Vec<Seen>,
    /// The bytes between the end of `X` and the start of `E`: the command's output.
    pub output: Vec<u8>,
    /// The bytes from where the line was typed up to `X`: the echo of the typing.
    pub echo: Vec<u8>,
    /// Everything captured when the next prompt was ready.
    pub bytes: Vec<u8>,
}

impl Ran {
    /// Short names of the markers, without `I` (see [`briefs_without_input`]).
    pub fn names(&self) -> Vec<String> {
        briefs_without_input(&self.markers)
    }

    pub fn output_text(&self) -> String {
        String::from_utf8_lossy(&self.output).into_owned()
    }

    fn position(&self, wanted: impl Fn(&VerifiedMarker) -> bool) -> &Seen {
        self.markers.iter().find(|seen| wanted(&seen.marker)).expect("marker is in the run")
    }

    /// The command-end marker.
    pub fn e(&self) -> &Seen {
        self.position(|m| matches!(m, VerifiedMarker::CommandEnd { .. }))
    }

    /// The prompt-start marker that follows the command.
    pub fn p(&self) -> &Seen {
        self.position(|m| matches!(m, VerifiedMarker::PromptStart))
    }

    /// The exit code the shell reported.
    pub fn exit(&self) -> Option<i32> {
        match self.e().marker {
            VerifiedMarker::CommandEnd { exit } => exit,
            _ => unreachable!("e() matched a CommandEnd"),
        }
    }

    /// The working directory reported after the command.
    pub fn cwd(&self) -> String {
        cwd_of(&self.markers)
    }
}

/// The working directory in a run of markers.
pub fn cwd_of(markers: &[Seen]) -> String {
    markers
        .iter()
        .find_map(|seen| match &seen.marker {
            VerifiedMarker::Cwd(cwd) => Some(cwd.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no W in {:?}", briefs(markers)))
}

impl Shell {
    /// Waits for the first prompt and returns the start-up markers.
    pub fn boot(&mut self) -> Vec<Seen> {
        self.until_input(START_TIMEOUT)
    }

    /// Types `line`, waits for the command to end and for the next prompt to be ready.
    pub fn run(&mut self, line: &str) -> Ran {
        let typed_at = self.cap.snapshot().len();
        self.type_line(line);
        self.finish_run(typed_at)
    }

    /// Like [`Shell::run`] for a command that was typed when the output was `typed_at` long.
    pub fn finish_run(&mut self, typed_at: usize) -> Ran {
        let mut markers = self.until(STEP_TIMEOUT, "the command end (E)", |m| {
            matches!(m, VerifiedMarker::CommandEnd { .. })
        });
        markers.extend(self.until_input(STEP_TIMEOUT));
        let bytes = self.cap.snapshot();
        let x = markers
            .iter()
            .find(|seen| matches!(seen.marker, VerifiedMarker::OutputStart { .. }))
            .unwrap_or_else(|| panic!("no X before E: {:?}\n{}", briefs(&markers), self.dump()));
        let e = markers
            .iter()
            .find(|seen| matches!(seen.marker, VerifiedMarker::CommandEnd { .. }))
            .expect("until() returned at E");
        let output = bytes[x.end..e.start].to_vec();
        let echo = bytes[typed_at.min(x.start)..x.start].to_vec();
        Ran { markers, output, echo, bytes }
    }

    /// Types `line` in a session that reports prompts but no command lines (integration
    /// level "partial"). Returns the markers up to the command end, which must not include an
    /// output start, and the bytes from the typing up to the command end.
    pub fn run_prompt_only(&mut self, line: &str) -> (Vec<String>, Vec<u8>) {
        let typed_at = self.cap.snapshot().len();
        self.type_line(line);
        let markers = self.until(STEP_TIMEOUT, "the command end (E)", |m| {
            matches!(m, VerifiedMarker::CommandEnd { .. })
        });
        let end = markers.last().expect("E").start;
        self.until_input(STEP_TIMEOUT);
        (briefs(&markers), self.cap.snapshot()[typed_at..end].to_vec())
    }

    /// Presses Enter on a line that holds only `blank` (nothing, or spaces) and returns the
    /// markers up to the next input start.
    pub fn enter_blank(&mut self, blank: &str) -> Vec<String> {
        self.type_line(blank);
        briefs_without_input(&self.until_input(STEP_TIMEOUT))
    }

    /// Waits for the first OSC at or after byte `from` that satisfies `wanted`.
    pub fn until_osc(&self, from: usize, what: &str, wanted: impl Fn(&Osc) -> bool) -> Osc {
        let found = self.cap.wait_until(self.left(STEP_TIMEOUT), |bytes| {
            scan_osc(bytes).into_iter().find(|osc| osc.start >= from && wanted(osc))
        });
        found.unwrap_or_else(|| {
            panic!("{:?}: {what} did not arrive.\nOutput:\n{}", self.target, self.dump())
        })
    }
}

/// The text of every OSC in `bytes[from..to]`, without the title updates (OSC 0) that shells
/// and the console host add around programs.
pub fn osc_texts(bytes: &[u8], from: usize, to: usize) -> Vec<String> {
    scan_osc(bytes)
        .into_iter()
        .filter(|osc| osc.start >= from && osc.end <= to && !osc.payload.starts_with(b"0;"))
        .map(|osc| osc.text())
        .collect()
}

/// Removes CSI sequences and all whitespace, so that text the shell wrapped or coloured can
/// be searched for.
pub fn squeeze(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if ('\u{40}'..='\u{7e}').contains(&c) {
                    break;
                }
            }
        } else if !c.is_whitespace() {
            out.push(c);
        }
    }
    out
}

/// `bytes` without what the console host and the terminal say to each other about the cursor:
/// the position request `CSI 6 n` and the positioning `CSI row ; column H`.
pub fn without_cursor_traffic(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"\x1b[") {
            let params =
                bytes[i + 2..].iter().take_while(|&&b| b.is_ascii_digit() || b == b';').count();
            let end = i + 2 + params;
            let request = &bytes[i + 2..end] == b"6" && bytes.get(end) == Some(&b'n');
            if request || bytes.get(end) == Some(&b'H') {
                i = end + 1;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

/// Whether `bytes[from..to]` holds nothing but verified-channel sequences.
pub fn only_verified_markers(bytes: &[u8], from: usize, to: usize) -> bool {
    let mut at = from;
    for osc in scan_osc(bytes) {
        if osc.start < from || osc.end > to {
            continue;
        }
        if osc.start != at || !osc.payload.starts_with(b"7711;") {
            return false;
        }
        at = osc.end;
    }
    at == to
}

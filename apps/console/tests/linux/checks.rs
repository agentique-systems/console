//! Named checks, as the Windows drivers print them: one line per check
//! (`CHECK <tab> scenario <tab> ok|FAIL|KNOWN <tab> what <tab> detail`), and `results.json`
//! with all of them in the results directory that `remote run` brings back.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// One named check.
#[derive(Debug, Clone)]
pub(crate) struct Check {
    pub(crate) scenario: String,
    pub(crate) what: String,
    pub(crate) ok: bool,
    /// A requirement of the daemon's side that is not met yet: reported, not counted.
    pub(crate) known: bool,
    pub(crate) detail: String,
}

/// The checks of one run, and its log.
pub(crate) struct Checks {
    list: Vec<Check>,
    out: PathBuf,
    started: Instant,
    /// Free-form figures for `results.json` (`"name": value`).
    figures: Vec<(String, String)>,
}

/// At most this many characters of a detail are kept.
const DETAIL_MAX: usize = 400;

impl Checks {
    /// Checks whose `results.json` goes to `out`.
    pub(crate) fn new(out: &Path) -> Checks {
        Checks {
            list: Vec::new(),
            out: out.to_owned(),
            started: Instant::now(),
            figures: Vec::new(),
        }
    }

    /// A line of the log, with the seconds since the start.
    pub(crate) fn log(&self, text: impl AsRef<str>) {
        println!("[{} s] {}", self.started.elapsed().as_secs(), text.as_ref());
    }

    /// Records a check; returns `ok`.
    pub(crate) fn check(
        &mut self,
        scenario: &str,
        what: &str,
        ok: bool,
        detail: impl AsRef<str>,
    ) -> bool {
        self.record(scenario, what, ok, false, detail.as_ref());
        ok
    }

    /// Records a requirement of the daemon's side: a failure is `KNOWN`, not counted.
    pub(crate) fn known(&mut self, scenario: &str, what: &str, ok: bool, detail: impl AsRef<str>) {
        self.record(scenario, what, true, !ok, detail.as_ref());
    }

    fn record(&mut self, scenario: &str, what: &str, ok: bool, known: bool, detail: &str) {
        let mut flat: String = detail.split_whitespace().collect::<Vec<_>>().join(" ");
        if flat.chars().count() > DETAIL_MAX {
            flat = flat.chars().take(DETAIL_MAX).collect::<String>() + "…";
        }
        let mark = if known {
            "KNOWN"
        } else if ok {
            "ok"
        } else {
            "FAIL"
        };
        println!("CHECK\t{scenario}\t{mark}\t{what}\t{flat}");
        self.list.push(Check {
            scenario: scenario.to_owned(),
            what: what.to_owned(),
            ok,
            known,
            detail: flat,
        });
    }

    /// A figure for `results.json` (a measurement, not a check).
    pub(crate) fn figure(&mut self, name: &str, value: impl std::fmt::Display) {
        self.figures.push((name.to_owned(), value.to_string()));
    }

    /// The failed checks so far.
    pub(crate) fn failed(&self) -> usize {
        self.list.iter().filter(|check| !check.ok).count()
    }

    /// The checks so far.
    pub(crate) fn all(&self) -> &[Check] {
        &self.list
    }

    /// Writes `results.json` and returns the number of failed checks.
    pub(crate) fn finish(&self) -> usize {
        let mut json = String::from("{\n  \"checks\": [\n");
        for (index, check) in self.list.iter().enumerate() {
            let comma = if index + 1 < self.list.len() { "," } else { "" };
            let _ = writeln!(
                json,
                "    {{\"scenario\": {}, \"what\": {}, \"ok\": {}, \"known\": {}, \"detail\": {}}}{comma}",
                quote(&check.scenario),
                quote(&check.what),
                check.ok,
                check.known,
                quote(&check.detail)
            );
        }
        let failed = self.failed();
        let known = self.list.iter().filter(|check| check.known).count();
        let _ = write!(json, "  ],\n  \"failed\": {failed},\n  \"known\": {known}");
        for (name, value) in &self.figures {
            let _ = write!(json, ",\n  {}: {}", quote(name), quote(value));
        }
        json.push_str("\n}\n");
        let _ = std::fs::create_dir_all(&self.out);
        let _ = std::fs::write(self.out.join("results.json"), json);
        self.log(format!(
            "done: {} checks, {failed} failed, {known} known gap(s) of the daemon's side",
            self.list.len()
        ));
        failed
    }
}

/// `text` as a JSON string.
pub(crate) fn quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

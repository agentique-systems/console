//! Results of the suite: one file per row, and the result document made from them
//! (spec §14.2: "results are recorded per platform, and for Windows per ConPTY build").
//!
//! Every row runs in a process of its own under `cargo-nextest`, so a row writes its result
//! to a file and then rebuilds the document from all files of the run, under a file lock.
//! Everything is below the system's temporary directory; the suite never writes into the
//! repository (the document is committed by a person after reading it).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The file name of the result document inside [`run_dir`].
pub const DOCUMENT: &str = "spike-a.md";

/// What a row came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Verdict {
    /// Every check of the row held.
    Pass,
    /// A check failed, or a step did not happen within the row's time limit.
    Fail,
    /// The row did not run: its shell or tool is not installed, or security software refused
    /// its launch. Nothing else is a reason to skip.
    Skip,
}

impl Verdict {
    /// `PASS`, `FAIL`, or `SKIP`.
    pub fn word(self) -> &'static str {
        match self {
            Verdict::Pass => "PASS",
            Verdict::Fail => "FAIL",
            Verdict::Skip => "SKIP",
        }
    }

    fn parse(word: &str) -> Option<Verdict> {
        [Verdict::Pass, Verdict::Fail, Verdict::Skip].into_iter().find(|v| v.word() == word)
    }
}

/// The result of one row of the case table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowResult {
    /// The ConPTY build (`pinned`, `inbox`), or `posix`.
    pub build: String,
    /// The shell's name.
    pub shell: String,
    /// The case's name.
    pub case: String,
    /// What the row came to.
    pub verdict: Verdict,
    /// One line: why the row failed or was skipped. Empty for a pass.
    pub reason: String,
    /// The evidence of a failure: failed checks, the document, the end of the byte stream.
    pub detail: String,
    /// Named facts for the document's tables (`seq.osc133` = `exact`, …), in order.
    pub facts: Vec<(String, String)>,
    /// How long the row took.
    pub millis: u128,
}

impl RowResult {
    /// The row's name: `build::shell::case`.
    pub fn name(&self) -> String {
        row_name(&self.build, &self.shell, &self.case)
    }

    fn fact(&self, key: &str) -> Option<&str> {
        self.facts.iter().find(|(name, _)| name == key).map(|(_, value)| value.as_str())
    }

    fn encode(&self) -> String {
        let one_line = |text: &str| text.replace(['\r', '\n'], " ");
        let mut text = String::new();
        let _ = writeln!(text, "build={}", one_line(&self.build));
        let _ = writeln!(text, "shell={}", one_line(&self.shell));
        let _ = writeln!(text, "case={}", one_line(&self.case));
        let _ = writeln!(text, "verdict={}", self.verdict.word());
        let _ = writeln!(text, "millis={}", self.millis);
        let _ = writeln!(text, "reason={}", one_line(&self.reason));
        for (key, value) in &self.facts {
            let _ = writeln!(text, "fact={}={}", one_line(key).replace('=', "_"), one_line(value));
        }
        text.push_str("detail:\n");
        text.push_str(&self.detail);
        text
    }

    fn decode(text: &str) -> Option<RowResult> {
        let (head, detail) = text.split_once("detail:\n")?;
        let mut result = RowResult {
            build: String::new(),
            shell: String::new(),
            case: String::new(),
            verdict: Verdict::Fail,
            reason: String::new(),
            detail: detail.to_owned(),
            facts: Vec::new(),
            millis: 0,
        };
        let mut verdict = None;
        for line in head.lines() {
            let (key, value) = line.split_once('=')?;
            match key {
                "build" => result.build = value.to_owned(),
                "shell" => result.shell = value.to_owned(),
                "case" => result.case = value.to_owned(),
                "verdict" => verdict = Verdict::parse(value),
                "millis" => result.millis = value.parse().ok()?,
                "reason" => result.reason = value.to_owned(),
                "fact" => {
                    let (name, value) = value.split_once('=')?;
                    result.facts.push((name.to_owned(), value.to_owned()));
                }
                _ => return None,
            }
        }
        result.verdict = verdict?;
        Some(result)
    }
}

/// The name of a row: `build::shell::case`.
pub fn row_name(build: &str, shell: &str, case: &str) -> String {
    format!("{build}::{shell}::{case}")
}

/// The identity of this run of the suite: `cargo-nextest` gives every process of one run the
/// same `NEXTEST_RUN_ID`; without it, the run is this process.
pub fn run_id() -> String {
    let named = std::env::var("NEXTEST_RUN_ID").ok().filter(|id| {
        !id.is_empty()
            && id.len() <= 64
            && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    });
    named.unwrap_or_else(|| format!("local-{}", std::process::id()))
}

/// The directory of this run's results: `<temporary directory>/console-spike-a/<run id>`.
pub fn run_dir() -> PathBuf {
    std::env::temp_dir().join("console-spike-a").join(run_id())
}

/// What the document says about the machine and the run, gathered by the suite.
#[derive(Debug, Clone, Default)]
pub struct Header {
    /// Lines about the platform, the ConPTY builds, and the shells that were found.
    pub lines: Vec<String>,
    /// The cases in the order of the matrix, with what each one checks.
    pub cases: Vec<(String, String)>,
    /// The shells in the order of the matrix.
    pub shells: Vec<String>,
    /// The builds in the order of the matrix.
    pub builds: Vec<String>,
    /// The sequence families of Spike E part 1: fact key and display name.
    pub families: Vec<(String, String)>,
}

/// Holds the run directory's lock file locked while it lives.
struct Locked(fs::File);

impl Locked {
    fn acquire(dir: &Path) -> io::Result<Locked> {
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("lock"))?;
        file.lock()?;
        Ok(Locked(file))
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn file_stem(name: &str) -> String {
    name.replace("::", "--")
}

/// Writes one row's result and rebuilds the document from every result of the run. Returns
/// the document's path.
pub fn record(dir: &Path, result: &RowResult, header: &Header) -> io::Result<PathBuf> {
    let rows = dir.join("rows");
    fs::create_dir_all(&rows)?;
    let _lock = Locked::acquire(dir)?;
    fs::write(rows.join(format!("{}.txt", file_stem(&result.name()))), result.encode())?;
    let results = read_results(&rows)?;
    let document = dir.join(DOCUMENT);
    let partial = dir.join(format!("{DOCUMENT}.new"));
    fs::write(&partial, render(&results, header))?;
    fs::rename(&partial, &document)?;
    // Where the latest run is, for whoever looks for the document afterwards.
    if let Some(root) = dir.parent() {
        let _ = fs::write(root.join("latest.txt"), document.to_string_lossy().as_bytes());
    }
    Ok(document)
}

fn read_results(rows: &Path) -> io::Result<Vec<RowResult>> {
    let mut results = Vec::new();
    for entry in fs::read_dir(rows)? {
        let path = entry?.path();
        if path.extension().is_some_and(|extension| extension == "txt")
            && let Some(result) = RowResult::decode(&fs::read_to_string(&path)?)
        {
            results.push(result);
        }
    }
    Ok(results)
}

/// A marker that says "security software refused this shell's launch in this run", so that
/// no later row starts the same launch again (ADR-008 Amendment B: stop at the first
/// refusal). Returns the text of the first refusal, if there was one.
pub fn refusal(dir: &Path, build: &str, shell: &str) -> Option<String> {
    fs::read_to_string(refusal_file(dir, build, shell)).ok()
}

/// Records the first refusal of a shell's launch in this run. A later one does not replace it.
pub fn record_refusal(dir: &Path, build: &str, shell: &str, text: &str) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let file = refusal_file(dir, build, shell);
    if !file.exists() {
        fs::write(file, text)?;
    }
    Ok(())
}

fn refusal_file(dir: &Path, build: &str, shell: &str) -> PathBuf {
    dir.join(format!("refused-{build}-{shell}.txt"))
}

/// Runs `start` while holding the launch lock of one shell, so that the rows of a run start
/// that shell one after the other: if a launch is refused, exactly one row has seen it
/// before the others look ([`refusal`]). The lock is held for the launch only.
pub fn serialized_launch<T>(dir: &Path, shell: &str, start: impl FnOnce() -> T) -> io::Result<T> {
    fs::create_dir_all(dir)?;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(format!("launch-{shell}.lock")))?;
    file.lock()?;
    let value = start();
    let _ = file.unlock();
    Ok(value)
}

fn cell(text: &str) -> String {
    text.replace('|', "\\|").replace(['\r', '\n'], " ")
}

/// The result document: the matrix per build, the sequence families per build, and the
/// evidence of every failure.
pub fn render(results: &[RowResult], header: &Header) -> String {
    let by_name: BTreeMap<String, &RowResult> =
        results.iter().map(|result| (result.name(), result)).collect();
    let count = |verdict: Verdict| results.iter().filter(|r| r.verdict == verdict).count();
    let mut text = String::new();
    text.push_str("# Spike A: block-first shell correctness through the session runtime\n\n");
    let _ = writeln!(
        text,
        "Generated by `integration-tests/tests/spike_a.rs` (WP M1-21). Rows: {} run, {} PASS, {} \
         FAIL, {} SKIP.\n",
        results.len(),
        count(Verdict::Pass),
        count(Verdict::Fail),
        count(Verdict::Skip)
    );
    for line in &header.lines {
        let _ = writeln!(text, "- {line}");
    }
    text.push('\n');

    text.push_str("## Cases\n\n| Case | What is asserted on the block document |\n|---|---|\n");
    for (case, what) in &header.cases {
        let _ = writeln!(text, "| `{case}` | {} |", cell(what));
    }
    text.push('\n');

    for build in &header.builds {
        let _ = writeln!(text, "## Matrix: {build}\n");
        let _ = write!(text, "| Case |");
        for shell in &header.shells {
            let _ = write!(text, " {shell} |");
        }
        text.push_str("\n|---|");
        text.push_str(&"---|".repeat(header.shells.len()));
        text.push('\n');
        for (case, _) in &header.cases {
            let _ = write!(text, "| `{case}` |");
            for shell in &header.shells {
                let word = match by_name.get(&row_name(build, shell, case)) {
                    Some(result) => result.verdict.word(),
                    None => "—",
                };
                let _ = write!(text, " {word} |");
            }
            text.push('\n');
        }
        text.push_str("\n`—`: no such row (the combination does not exist or was not run).\n\n");
    }

    if !header.families.is_empty() {
        text.push_str(
            "## Sequence families per ConPTY build (Spike E part 1)\n\nEach sequence was \
             written by a program inside the shell between two pieces of text in one write, and \
             judged on the bytes the session read: **exact** (byte-identical, between its text), \
             **early** or **late** (byte-identical, on the wrong side of its text), **displaced** \
             (between its text with other bytes next to it), **lost** (not byte-identical \
             anywhere), **no text** (the text itself did not arrive).\n\n",
        );
        let _ = write!(text, "| Build | Shell |");
        for (_, family) in &header.families {
            let _ = write!(text, " {family} |");
        }
        text.push_str("\n|---|---|");
        text.push_str(&"---|".repeat(header.families.len()));
        text.push('\n');
        for build in &header.builds {
            for shell in &header.shells {
                let Some(result) = results
                    .iter()
                    .find(|r| &r.build == build && &r.shell == shell && r.fact("seq").is_some())
                else {
                    continue;
                };
                let _ = write!(text, "| {build} | {shell} |");
                for (key, _) in &header.families {
                    let _ = write!(text, " {} |", cell(result.fact(key).unwrap_or("not run")));
                }
                text.push('\n');
            }
        }
        text.push('\n');
    }

    let mut skipped: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for result in results.iter().filter(|result| result.verdict == Verdict::Skip) {
        skipped.entry(result.reason.as_str()).or_default().push(result.name());
    }
    if !skipped.is_empty() {
        text.push_str("## Skipped rows\n\n");
        for (reason, mut rows) in skipped {
            rows.sort();
            let _ = writeln!(text, "- **SKIP: {}** ({} rows): {}", cell(reason), rows.len(), {
                let shown: Vec<&str> = rows.iter().map(String::as_str).take(4).collect();
                let more = rows.len().saturating_sub(shown.len());
                let list = shown.join(", ");
                if more > 0 { format!("{list}, and {more} more") } else { list }
            });
        }
        text.push('\n');
    }

    let mut failed: Vec<&RowResult> =
        results.iter().filter(|result| result.verdict == Verdict::Fail).collect();
    failed.sort_by_key(|result| result.name());
    if !failed.is_empty() {
        text.push_str("## Failed rows\n\n");
        for result in &failed {
            let _ = writeln!(text, "### `{}`\n", result.name());
            let _ = writeln!(text, "{}\n", result.reason);
            let _ = writeln!(text, "```text\n{}\n```\n", result.detail.trim_end());
        }
    }

    let mut noted: Vec<&RowResult> = results
        .iter()
        .filter(|result| result.facts.iter().any(|(key, _)| key.starts_with("note.")))
        .collect();
    noted.sort_by_key(|result| result.name());
    if !noted.is_empty() {
        text.push_str("## Notes per row\n\n");
        for result in noted {
            let notes: Vec<String> = result
                .facts
                .iter()
                .filter_map(|(key, value)| {
                    key.strip_prefix("note.").map(|key| format!("{key}: `{}`", cell(value)))
                })
                .collect();
            let _ = writeln!(text, "- `{}`: {}", result.name(), notes.join("; "));
        }
        text.push('\n');
    }

    text.push_str("## Process proof\n\n");
    let ran: Vec<&RowResult> = results.iter().filter(|r| r.fact("proof").is_some()).collect();
    let clean = ran.iter().filter(|r| r.fact("proof.clean") == Some("yes")).count();
    let _ = writeln!(
        text,
        "{} rows started a session; {} of them ended with every started process proven gone \
         (through the handle taken at its start: process id, image, creation not before the \
         start) and with an empty session job.\n",
        ran.len(),
        clean
    );
    for result in ran.iter().filter(|r| r.fact("proof.clean") != Some("yes")) {
        let _ = writeln!(text, "- `{}`: {}", result.name(), result.fact("proof").unwrap_or(""));
    }
    if let Some(example) = ran.first() {
        let _ = writeln!(
            text,
            "\nExample (`{}`): {}",
            example.name(),
            example.fact("proof").unwrap_or("")
        );
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(build: &str, shell: &str, case: &str, verdict: Verdict) -> RowResult {
        RowResult {
            build: build.to_owned(),
            shell: shell.to_owned(),
            case: case.to_owned(),
            verdict,
            reason: if verdict == Verdict::Pass { String::new() } else { "why | not".to_owned() },
            detail: "line one\nline = two\n".to_owned(),
            facts: vec![
                ("seq".to_owned(), "1".to_owned()),
                ("seq.osc133".to_owned(), "exact".to_owned()),
                ("proof".to_owned(), "pid 1 = gone".to_owned()),
                ("proof.clean".to_owned(), "yes".to_owned()),
                ("note.policy".to_owned(), "RemoteSigned".to_owned()),
            ],
            millis: 1234,
        }
    }

    fn header() -> Header {
        Header {
            lines: vec!["a machine".to_owned()],
            cases: vec![("a_one".to_owned(), "what".to_owned())],
            shells: vec!["bash".to_owned(), "zsh".to_owned()],
            builds: vec!["pinned".to_owned(), "inbox".to_owned()],
            families: vec![("seq.osc133".to_owned(), "OSC 133".to_owned())],
        }
    }

    #[test]
    fn a_result_survives_its_file() {
        for verdict in [Verdict::Pass, Verdict::Fail, Verdict::Skip] {
            let original = result("pinned", "bash", "a_one", verdict);
            assert_eq!(RowResult::decode(&original.encode()), Some(original));
        }
        assert_eq!(RowResult::decode("not a result"), None);
    }

    #[test]
    fn the_document_is_rebuilt_from_every_row_of_the_run() {
        let dir = tempfile::tempdir().expect("temp dir");
        let header = header();
        record(dir.path(), &result("pinned", "bash", "a_one", Verdict::Pass), &header).expect("1");
        record(dir.path(), &result("inbox", "bash", "a_one", Verdict::Fail), &header).expect("2");
        let path = record(dir.path(), &result("pinned", "zsh", "a_one", Verdict::Skip), &header)
            .expect("3");
        let text = fs::read_to_string(path).expect("document");
        assert!(text.contains("3 run, 1 PASS, 1 FAIL, 1 SKIP"), "{text}");
        assert!(text.contains("| `a_one` | PASS | SKIP |"), "{text}");
        assert!(text.contains("| `a_one` | FAIL | — |"), "{text}");
        assert!(text.contains("### `inbox::bash::a_one`") && text.contains("line = two"));
        assert!(text.contains("| pinned | bash | exact |"), "{text}");
        assert!(text.contains("**SKIP: why \\| not** (1 rows): pinned::zsh::a_one"), "{text}");
        assert!(text.contains("- `inbox::bash::a_one`: policy: `RemoteSigned`"), "{text}");
        // The same row again replaces its earlier result.
        record(dir.path(), &result("inbox", "bash", "a_one", Verdict::Pass), &header).expect("4");
        let text = fs::read_to_string(dir.path().join(DOCUMENT)).expect("document");
        assert!(text.contains("3 run, 2 PASS, 0 FAIL, 1 SKIP"), "{text}");
    }

    #[test]
    fn the_first_refusal_of_a_shell_stays() {
        let dir = tempfile::tempdir().expect("temp dir");
        assert_eq!(refusal(dir.path(), "pinned", "pwsh"), None);
        record_refusal(dir.path(), "pinned", "pwsh", "first").expect("written");
        record_refusal(dir.path(), "pinned", "pwsh", "second").expect("kept");
        assert_eq!(refusal(dir.path(), "pinned", "pwsh").as_deref(), Some("first"));
        assert_eq!(refusal(dir.path(), "inbox", "pwsh"), None);
        let value = serialized_launch(dir.path(), "pwsh", || 7).expect("locked");
        assert_eq!(value, 7);
    }
}

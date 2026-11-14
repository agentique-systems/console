//! Storing baselines (spec §2.4: "Each platform has its own stored baseline on fixed
//! reference hardware").
//!
//! A benchmark run only ever writes result files outside the repository. Turning a run into
//! the stored baseline is a separate, explicit step, `bench-compare --save-baseline`, and
//! this module is that step. It refuses anything that would make the baseline dishonest:
//!
//! * a result measured on a tree with uncommitted changes, or whose commit or tree state is
//!   unknown — the number could not be reproduced from the commit it names;
//! * a result whose machine is unknown — it could never be compared with anything;
//! * results that are not one run on one machine at one commit ([`crate::runset`]): files
//!   left over from an earlier run must not become baselines;
//! * a result without samples, with a batch of zero, or with an unusable gate value;
//! * a missing statement of the machine conditions: the caller must say `quiet` or `shared`,
//!   and the word is written into every file, where the gate reads it back.
//!
//! All results are checked before anything is written: either the whole run becomes the
//! baseline, or nothing changes.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use crate::machine::UNKNOWN;
use crate::result::{BenchResult, MachineConditions, read_result, write_result};
use crate::runset::check_run_set;

/// Why one result cannot become a baseline.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    /// The file could not be read or is not a result of the current schema version.
    #[error("unreadable: {0}")]
    Unreadable(String),
    /// The file name is not the metric name stored inside the file.
    #[error("the file holds metric {0:?}, which is not its file name")]
    WrongName(String),
    /// The result was measured with uncommitted changes in the working tree.
    #[error("measured on a dirty working tree (commit {0}): commit the changes and measure again")]
    DirtyTree(String),
    /// The result does not know its commit or whether the tree was clean.
    #[error("the commit or the state of the working tree is unknown")]
    UnknownTree,
    /// The result has no samples, a batch of zero, or a gate value that cannot anchor a
    /// relative comparison.
    #[error("unusable: {0}")]
    Unusable(String),
    /// The result already states other machine conditions than the caller.
    #[error("the result already states the conditions {0:?}")]
    ConditionsConflict(&'static str),
    /// The result does not know which machine produced it.
    #[error("the machine is unknown ({0} could not be determined)")]
    UnknownMachine(&'static str),
    /// The run directory is not one run on one machine at one commit, for example because it
    /// holds files left over from an earlier run. The text names the problem.
    #[error("not one run: {0}")]
    NotOneRun(String),
}

/// What [`save_baselines`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveReport {
    /// The conditions written into every stored file.
    pub conditions: MachineConditions,
    /// One entry per `*.json` file of the run, sorted by name: the stored path, or why the
    /// result was refused.
    pub entries: Vec<(String, Result<PathBuf, Refusal>)>,
}

impl SaveReport {
    /// Number of refused results.
    #[must_use]
    pub fn refusals(&self) -> usize {
        self.entries.iter().filter(|(_, outcome)| outcome.is_err()).count()
    }

    /// True when at least one baseline was written and nothing was refused. When anything was
    /// refused, nothing was written.
    #[must_use]
    pub fn saved(&self) -> bool {
        !self.entries.is_empty() && self.refusals() == 0
    }
}

impl fmt::Display for SaveReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let saved = self.saved();
        for (name, outcome) in &self.entries {
            match outcome {
                Ok(path) if saved => writeln!(f, "SAVED      {name}: {}", path.display())?,
                Ok(_) => writeln!(f, "NOT SAVED  {name}: another result was refused")?,
                Err(refusal) => writeln!(f, "REFUSED    {name}: {refusal}")?,
            }
        }
        if saved {
            write!(
                f,
                "{} baseline(s) stored, conditions: {}; review the diff before committing",
                self.entries.len(),
                self.conditions.as_str()
            )
        } else if self.entries.is_empty() {
            write!(f, "no result files found: nothing stored")
        } else {
            write!(f, "{} result(s) refused: nothing stored", self.refusals())
        }
    }
}

/// Checks one result of a run and returns it stamped with `conditions`.
fn checked(path: &Path, name: &str, conditions: MachineConditions) -> Result<BenchResult, Refusal> {
    let mut result = read_result(path).map_err(|e| Refusal::Unreadable(e.to_string()))?;
    if result.metric != name {
        return Err(Refusal::WrongName(result.metric));
    }
    let commit = &result.machine.git_commit;
    match result.machine.git_dirty {
        Some(false) if commit != UNKNOWN && !commit.trim().is_empty() => {}
        Some(true) => return Err(Refusal::DirtyTree(commit.clone())),
        Some(false) | None => return Err(Refusal::UnknownTree),
    }
    if let Some(fact) = result.machine.unknown_identity_fact() {
        return Err(Refusal::UnknownMachine(fact));
    }
    if result.summary.count == 0 {
        return Err(Refusal::Unusable("no samples".to_owned()));
    }
    if result.batch == 0 {
        return Err(Refusal::Unusable("batch of zero".to_owned()));
    }
    let gate = result.gate.of(&result.summary);
    if !gate.is_finite() || gate <= 0.0 {
        return Err(Refusal::Unusable(format!("gate value {gate}")));
    }
    match result.machine_conditions {
        Some(stated) if stated != conditions => {
            return Err(Refusal::ConditionsConflict(stated.as_str()));
        }
        _ => result.machine_conditions = Some(conditions),
    }
    Ok(result)
}

/// Stores every result in `run_dir` as the baseline of the same name in `baseline_dir`,
/// stamped with `conditions` (spec §2.4).
///
/// Nothing is written unless every result is acceptable (see the module documentation).
/// Fails with an I/O error when `run_dir` cannot be listed, when it is the baseline
/// directory itself, or when a baseline cannot be written.
pub fn save_baselines(
    run_dir: &Path,
    baseline_dir: &Path,
    conditions: MachineConditions,
) -> io::Result<SaveReport> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(run_dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "json")
            && path.is_file()
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        {
            names.push(stem.to_owned());
        }
    }
    names.sort();
    // A run directory that is the baseline directory would be "stored" over itself.
    if let (Ok(run), Ok(baselines)) =
        (std::fs::canonicalize(run_dir), std::fs::canonicalize(baseline_dir))
        && run == baselines
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "the run directory and the baseline directory are the same ({})",
                run_dir.display()
            ),
        ));
    }

    let mut checked: Vec<(String, Result<BenchResult, Refusal>)> = names
        .into_iter()
        .map(|name| {
            let outcome = checked(&run_dir.join(format!("{name}.json")), &name, conditions);
            (name, outcome)
        })
        .collect();
    // The results that are acceptable one by one must also be one run.
    let problems = {
        let acceptable: Vec<&BenchResult> =
            checked.iter().filter_map(|(_, outcome)| outcome.as_ref().ok()).collect();
        check_run_set(&acceptable)
    };
    if let Some(problem) = problems.first() {
        for (_, outcome) in &mut checked {
            if outcome.is_ok() {
                *outcome = Err(Refusal::NotOneRun(problem.to_string()));
            }
        }
    }
    let write = !checked.is_empty() && checked.iter().all(|(_, outcome)| outcome.is_ok());

    let mut entries = Vec::with_capacity(checked.len());
    for (name, outcome) in checked {
        let stored = match outcome {
            Ok(result) if write => Ok(write_result(baseline_dir, &result)?),
            Ok(result) => Ok(baseline_dir.join(format!("{}.json", result.metric))),
            Err(refusal) => Err(refusal),
        };
        entries.push((name, stored));
    }
    Ok(SaveReport { conditions, entries })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::latency::Summary;
    use crate::result::testing::{Change, latency_result};

    /// A result as a benchmark run writes it: clean tree, no stated conditions.
    fn run_result(metric: &str) -> BenchResult {
        let mut r = latency_result(metric, 1000.0);
        r.machine_conditions = None;
        r
    }

    struct Dirs {
        _root: tempfile::TempDir,
        run: PathBuf,
        baseline: PathBuf,
    }

    fn dirs(results: &[BenchResult]) -> Dirs {
        let root = tempfile::tempdir().unwrap();
        let run = root.path().join("run");
        let baseline = root.path().join("baselines").join("windows");
        std::fs::create_dir_all(&run).unwrap();
        for r in results {
            write_result(&run, r).unwrap();
        }
        Dirs { _root: root, run, baseline }
    }

    fn stored(dir: &Path) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
        let mut names: Vec<String> =
            entries.map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    #[test]
    fn a_clean_run_is_stored_with_its_conditions() {
        let d = dirs(&[run_result("M-03.a"), run_result("M-03.b")]);
        let report = save_baselines(&d.run, &d.baseline, MachineConditions::Shared).unwrap();
        assert!(report.saved(), "{report}");
        assert_eq!(report.refusals(), 0);
        assert_eq!(stored(&d.baseline), ["M-03.a.json", "M-03.b.json"]);
        for name in ["M-03.a", "M-03.b"] {
            let baseline = read_result(&d.baseline.join(format!("{name}.json"))).unwrap();
            assert_eq!(baseline.machine_conditions, Some(MachineConditions::Shared));
            // Apart from the stamp the baseline is the measured result.
            let mut expected = run_result(name);
            expected.machine_conditions = Some(MachineConditions::Shared);
            assert_eq!(baseline, expected);
        }
        let text = report.to_string();
        assert!(text.contains("SAVED      M-03.a"), "{text}");
        assert!(
            text.ends_with(
                "2 baseline(s) stored, conditions: shared; review the diff before committing"
            ),
            "{text}"
        );

        // Storing again with the same word replaces the files; the run itself is untouched.
        let again = save_baselines(&d.run, &d.baseline, MachineConditions::Shared).unwrap();
        assert!(again.saved());
        assert_eq!(read_result(&d.run.join("M-03.a.json")).unwrap().machine_conditions, None);
    }

    #[test]
    fn one_dirty_result_keeps_the_whole_run_out() {
        let mut dirty = run_result("M-03.dirty");
        dirty.machine.git_dirty = Some(true);
        let d = dirs(&[run_result("M-03.a"), dirty]);
        let report = save_baselines(&d.run, &d.baseline, MachineConditions::Quiet).unwrap();
        assert!(!report.saved());
        assert_eq!(report.refusals(), 1);
        assert!(stored(&d.baseline).is_empty(), "{:?}", stored(&d.baseline));
        let text = report.to_string();
        assert!(text.contains("REFUSED    M-03.dirty: measured on a dirty working tree"), "{text}");
        assert!(text.contains("NOT SAVED  M-03.a"), "{text}");
        assert!(text.ends_with("1 result(s) refused: nothing stored"), "{text}");
    }

    #[test]
    fn an_unknown_tree_state_or_commit_is_refused() {
        let mut no_state = run_result("M-03.a");
        no_state.machine.git_dirty = None;
        let mut no_commit = run_result("M-03.b");
        no_commit.machine.git_commit = UNKNOWN.to_owned();
        let d = dirs(&[no_state, no_commit]);
        let report = save_baselines(&d.run, &d.baseline, MachineConditions::Quiet).unwrap();
        assert_eq!(report.refusals(), 2);
        assert!(report.entries.iter().all(|(_, o)| o == &Err(Refusal::UnknownTree)), "{report}");
        assert!(stored(&d.baseline).is_empty());
    }

    #[test]
    fn unusable_results_are_refused() {
        let mut empty = run_result("M-03.empty");
        empty.summary = Summary::EMPTY;
        let mut zero_batch = run_result("M-03.batch");
        zero_batch.batch = 0;
        let mut zero_gate = run_result("M-03.gate");
        zero_gate.summary.p95 = 0.0;
        let mut conflict = run_result("M-03.conflict");
        conflict.machine_conditions = Some(MachineConditions::Shared);
        let d = dirs(&[empty, zero_batch, zero_gate, conflict]);
        std::fs::write(d.run.join("M-03.garbage.json"), "{").unwrap();
        // A copy under another name: the name would not match the metric inside.
        std::fs::copy(d.run.join("M-03.gate.json"), d.run.join("M-03.copy.json")).unwrap();
        // Not a result file: ignored.
        std::fs::write(d.run.join("notes.txt"), "hello").unwrap();

        let report = save_baselines(&d.run, &d.baseline, MachineConditions::Quiet).unwrap();
        assert_eq!(report.entries.len(), 6);
        assert_eq!(report.refusals(), 6, "{report}");
        let text = report.to_string();
        for needle in [
            "REFUSED    M-03.empty: unusable: no samples",
            "REFUSED    M-03.batch: unusable: batch of zero",
            "REFUSED    M-03.gate: unusable: gate value 0",
            "REFUSED    M-03.conflict: the result already states the conditions \"shared\"",
            "REFUSED    M-03.garbage: unreadable:",
            "REFUSED    M-03.copy: the file holds metric \"M-03.gate\"",
        ] {
            assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
        }
        assert!(stored(&d.baseline).is_empty());
    }

    #[test]
    fn results_of_different_commits_are_not_mixed_into_one_baseline_set() {
        let mut stale = run_result("M-03.stale");
        stale.machine.git_commit = "f".repeat(40);
        let d = dirs(&[run_result("M-03.a"), stale]);
        let report = save_baselines(&d.run, &d.baseline, MachineConditions::Quiet).unwrap();
        assert_eq!(report.refusals(), 2, "{report}");
        assert!(
            report.to_string().contains("not one run: the results were measured at 2 commits"),
            "{report}"
        );
        assert!(stored(&d.baseline).is_empty());
    }

    #[test]
    fn stale_files_of_another_run_or_machine_keep_the_whole_run_out() {
        let mut stale = run_result("M-03.stale");
        stale.run_id = "run-0".into();
        let d = dirs(&[run_result("M-03.a"), stale]);
        let report = save_baselines(&d.run, &d.baseline, MachineConditions::Quiet).unwrap();
        assert_eq!(report.refusals(), 2, "{report}");
        assert!(
            report.to_string().contains("not one run: the results come from 2 runs"),
            "{report}"
        );
        assert!(stored(&d.baseline).is_empty());

        let mut unstamped = run_result("M-03.old");
        unstamped.run_id = String::new();
        let d = dirs(&[run_result("M-03.a"), unstamped]);
        let report = save_baselines(&d.run, &d.baseline, MachineConditions::Quiet).unwrap();
        assert_eq!(report.refusals(), 2, "{report}");
        assert!(report.to_string().contains("carry no run ID"), "{report}");

        let mut elsewhere = run_result("M-03.b");
        elsewhere.machine.logical_cores = 4;
        let d = dirs(&[run_result("M-03.a"), elsewhere]);
        let report = save_baselines(&d.run, &d.baseline, MachineConditions::Quiet).unwrap();
        assert_eq!(report.refusals(), 2, "{report}");
        assert!(report.to_string().contains("different machines: logical_cores"), "{report}");
        assert!(stored(&d.baseline).is_empty());
    }

    #[test]
    fn a_result_from_an_unknown_machine_is_refused() {
        let changes: [(&str, Change); 3] = [
            ("cpu_model", |r| r.machine.cpu_model = UNKNOWN.into()),
            ("os_build", |r| r.machine.os_build = UNKNOWN.into()),
            ("logical_cores", |r| r.machine.logical_cores = 0),
        ];
        for (fact, change) in changes {
            // Every result of the run has the same unknown fact: as strings they agree.
            let mut a = run_result("M-03.a");
            let mut b = run_result("M-03.b");
            change(&mut a);
            change(&mut b);
            let d = dirs(&[a, b]);
            let report = save_baselines(&d.run, &d.baseline, MachineConditions::Quiet).unwrap();
            assert_eq!(report.refusals(), 2, "{report}");
            assert!(
                report.entries.iter().all(|(_, o)| o == &Err(Refusal::UnknownMachine(fact))),
                "{report}"
            );
            assert!(stored(&d.baseline).is_empty());
        }
    }

    #[test]
    fn an_empty_run_stores_nothing_and_a_missing_directory_is_an_error() {
        let d = dirs(&[]);
        let report = save_baselines(&d.run, &d.baseline, MachineConditions::Quiet).unwrap();
        assert!(!report.saved());
        assert_eq!(report.to_string(), "no result files found: nothing stored");
        assert!(
            save_baselines(&d.run.join("nope"), &d.baseline, MachineConditions::Quiet).is_err()
        );
    }

    #[test]
    fn a_run_cannot_be_stored_over_itself() {
        let d = dirs(&[run_result("M-03.a")]);
        let err = save_baselines(&d.run, &d.run, MachineConditions::Quiet).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        // The run file is untouched: still without stated conditions.
        assert_eq!(read_result(&d.run.join("M-03.a.json")).unwrap().machine_conditions, None);
    }
}

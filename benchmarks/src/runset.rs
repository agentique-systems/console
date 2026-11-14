//! Checks on a set of results taken together (spec §2.4: a gate judges one run against the
//! stored baselines of one platform).
//!
//! [`compare()`](crate::compare()) judges one result against one baseline. That is not
//! enough to trust a directory of results: files left over from an earlier run can stand in
//! for a benchmark that no longer runs, results from two commits or two machines can be
//! mixed, and a result measured on a dirty tree names a commit that does not contain the
//! measured code. [`check_run_set`] finds these cases; the gate and the baseline store both
//! use it.

use std::collections::BTreeSet;
use std::fmt;

use crate::result::BenchResult;

/// Why a set of results is not one clean run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetProblem {
    /// Results without a run ID: written by a benchmark build from before run IDs existed,
    /// or copied from a baseline directory.
    NoRunId {
        /// The affected metrics, sorted.
        metrics: Vec<String>,
    },
    /// Results of more than one run: stale files, or suites that were not given the same
    /// `--run-id`.
    MixedRuns {
        /// The distinct run IDs, sorted.
        run_ids: Vec<String>,
    },
    /// Results from more than one machine.
    MixedMachines {
        /// The first identifying fact that differs.
        fact: &'static str,
        /// Its distinct values, sorted.
        values: Vec<String>,
    },
    /// Results measured at more than one commit.
    MixedCommits {
        /// The distinct commits, sorted.
        commits: Vec<String>,
    },
    /// Results measured on a working tree with uncommitted changes, or whose tree state is
    /// unknown.
    Dirty {
        /// The affected metrics, sorted.
        metrics: Vec<String>,
    },
}

impl SetProblem {
    /// Whether `--allow-dirty-current` tolerates this problem: a developer checking
    /// uncommitted work, possibly across a commit made between two suites. Nothing tolerates
    /// the others.
    #[must_use]
    pub fn is_about_the_tree(&self) -> bool {
        matches!(self, SetProblem::Dirty { .. } | SetProblem::MixedCommits { .. })
    }
}

/// Reads one identifying fact of a result's machine as text.
type Fact = fn(&BenchResult) -> String;

/// At most three items of `items`, then how many more there are.
fn some_of(items: &[String]) -> String {
    let shown: Vec<&str> = items.iter().take(3).map(String::as_str).collect();
    match items.len().saturating_sub(shown.len()) {
        0 => shown.join(", "),
        more => format!("{}, and {more} more", shown.join(", ")),
    }
}

impl fmt::Display for SetProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SetProblem::NoRunId { metrics } => write!(
                f,
                "{} result(s) carry no run ID ({}): they were not written by this version of \
                 the benchmarks; run them again",
                metrics.len(),
                some_of(metrics)
            ),
            SetProblem::MixedRuns { run_ids } => write!(
                f,
                "the results come from {} runs ({}): use a fresh --out directory, or pass the \
                 same --run-id to every suite of one run",
                run_ids.len(),
                some_of(run_ids)
            ),
            SetProblem::MixedMachines { fact, values } => write!(
                f,
                "the results come from different machines: {fact} is {}",
                values.iter().map(|v| format!("{v:?}")).collect::<Vec<_>>().join(" and ")
            ),
            SetProblem::MixedCommits { commits } => write!(
                f,
                "the results were measured at {} commits ({})",
                commits.len(),
                some_of(commits)
            ),
            SetProblem::Dirty { metrics } => write!(
                f,
                "{} result(s) were measured on a working tree with uncommitted changes or in \
                 an unknown state ({})",
                metrics.len(),
                some_of(metrics)
            ),
        }
    }
}

/// Everything that keeps `results` from being one clean run on one machine: in this order,
/// missing run IDs, several run IDs, several machines, several commits, dirty trees. Empty
/// for an empty set.
///
/// The machine identity is `cpu_model`, `logical_cores`, `os`, and the whole `os_build`:
/// within one run even the update revision cannot change.
#[must_use]
pub fn check_run_set(results: &[&BenchResult]) -> Vec<SetProblem> {
    let mut problems = Vec::new();
    let sorted = |set: BTreeSet<String>| set.into_iter().collect::<Vec<String>>();
    let metrics_where = |predicate: &dyn Fn(&BenchResult) -> bool| {
        sorted(results.iter().filter(|r| predicate(r)).map(|r| r.metric.clone()).collect())
    };

    let unstamped = metrics_where(&|r| r.run_id.is_empty());
    if !unstamped.is_empty() {
        problems.push(SetProblem::NoRunId { metrics: unstamped });
    }
    let run_ids =
        sorted(results.iter().filter(|r| !r.run_id.is_empty()).map(|r| r.run_id.clone()).collect());
    if run_ids.len() > 1 {
        problems.push(SetProblem::MixedRuns { run_ids });
    }

    let facts: [(&'static str, Fact); 4] = [
        ("cpu_model", |r| r.machine.cpu_model.clone()),
        ("logical_cores", |r| r.machine.logical_cores.to_string()),
        ("os", |r| r.machine.os.clone()),
        ("os_build", |r| r.machine.os_build.clone()),
    ];
    for (fact, value) in facts {
        let values = sorted(results.iter().map(|r| value(r)).collect());
        if values.len() > 1 {
            problems.push(SetProblem::MixedMachines { fact, values });
            break;
        }
    }

    let commits = sorted(results.iter().map(|r| r.machine.git_commit.clone()).collect());
    if commits.len() > 1 {
        problems.push(SetProblem::MixedCommits { commits });
    }
    let dirty = metrics_where(&|r| r.machine.git_dirty != Some(false));
    if !dirty.is_empty() {
        problems.push(SetProblem::Dirty { metrics: dirty });
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::result::testing::{Change, latency_result};

    fn check(results: &[BenchResult]) -> Vec<SetProblem> {
        check_run_set(&results.iter().collect::<Vec<_>>())
    }

    #[test]
    fn one_clean_run_on_one_machine_has_no_problems() {
        assert_eq!(check(&[]), []);
        assert_eq!(check(&[latency_result("a", 1.0), latency_result("b", 2.0)]), []);
    }

    #[test]
    fn stale_and_unstamped_results_are_found() {
        let mut stale = latency_result("stale", 1.0);
        stale.run_id = "run-0".into();
        let mut unstamped = latency_result("old", 1.0);
        unstamped.run_id = String::new();
        let problems = check(&[latency_result("a", 1.0), stale.clone(), unstamped]);
        assert_eq!(
            problems,
            [
                SetProblem::NoRunId { metrics: vec!["old".into()] },
                SetProblem::MixedRuns { run_ids: vec!["run-0".into(), "run-1".into()] },
            ]
        );
        assert!(problems.iter().all(|p| !p.is_about_the_tree()));
        let text = problems[1].to_string();
        assert!(text.contains("2 runs (run-0, run-1)") && text.contains("--run-id"), "{text}");

        // Unstamped results alone are not "one run" either.
        let mut only = latency_result("old", 1.0);
        only.run_id = String::new();
        assert_eq!(check(&[only]), [SetProblem::NoRunId { metrics: vec!["old".into()] }]);
    }

    #[test]
    fn results_of_two_machines_are_found_by_every_identifying_fact() {
        let changes: [(&str, Change); 4] = [
            ("cpu_model", |r| r.machine.cpu_model = "Other CPU".into()),
            ("logical_cores", |r| r.machine.logical_cores = 4),
            ("os", |r| r.machine.os = "Other OS".into()),
            // Within one run even the update revision is the same.
            ("os_build", |r| r.machine.os_build = "1.2.3.4".into()),
        ];
        for (fact, change) in changes {
            let mut other = latency_result("b", 1.0);
            change(&mut other);
            let problems = check(&[latency_result("a", 1.0), other]);
            assert!(
                matches!(&problems[..], [SetProblem::MixedMachines { fact: f, values }]
                    if *f == fact && values.len() == 2),
                "{fact}: {problems:?}"
            );
            assert!(!problems[0].is_about_the_tree());
        }
        // Facts that do not identify the machine may differ.
        let mut other = latency_result("b", 1.0);
        other.machine.cpu_load_percent = Some(99);
        assert_eq!(check(&[latency_result("a", 1.0), other]), []);
    }

    #[test]
    fn mixed_commits_and_dirty_trees_are_problems_about_the_tree() {
        let mut other_commit = latency_result("b", 1.0);
        other_commit.machine.git_commit = "f".repeat(40);
        let mut dirty = latency_result("c", 1.0);
        dirty.machine.git_dirty = Some(true);
        let mut unknown = latency_result("d", 1.0);
        unknown.machine.git_dirty = None;
        let problems = check(&[latency_result("a", 1.0), other_commit, dirty, unknown]);
        assert!(
            matches!(&problems[..], [
                SetProblem::MixedCommits { commits },
                SetProblem::Dirty { metrics },
            ] if commits.len() == 2 && metrics == &["c".to_owned(), "d".to_owned()]),
            "{problems:?}"
        );
        assert!(problems.iter().all(SetProblem::is_about_the_tree));
        assert!(problems[1].to_string().contains("2 result(s) were measured on a working tree"));
    }

    #[test]
    fn long_lists_are_shortened_in_messages() {
        let metrics: Vec<String> = (1..=5).map(|i| format!("m{i}")).collect();
        let text = SetProblem::NoRunId { metrics }.to_string();
        assert!(text.contains("5 result(s) carry no run ID (m1, m2, m3, and 2 more)"), "{text}");
    }
}

//! Console output shared by the result-writing bench targets (spec §2.4: measurements are
//! reported with their machine and conditions).

use std::path::Path;

use crate::latency::Summary;
use crate::machine::MachineInfo;
use crate::result::{BenchResult, read_result, write_result};

/// The machine and build facts of a run, as the lines every bench target prints first.
#[must_use]
pub fn machine_text(m: &MachineInfo) -> String {
    format!(
        "machine: {} ({}), {}\n         {}, {} logical cores, {:.1} GiB RAM\n         {}, \
         profile {} (opt-level {}, codegen-units {}, debug assertions {}), commit {}{}\n         \
         real-time AV {:?}, display {:?} Hz, priority {:?}, CPU load before run {:?} %\n",
        m.os,
        m.os_build,
        m.arch,
        m.cpu_model,
        m.logical_cores,
        m.ram_bytes as f64 / (1u64 << 30) as f64,
        m.rustc,
        m.profile,
        m.opt_level,
        m.codegen_units,
        if m.debug_assertions { "on" } else { "off" },
        m.git_commit,
        match m.git_dirty {
            Some(true) => " (dirty: cannot become a baseline)",
            Some(false) => "",
            None => " (tree state unknown: cannot become a baseline)",
        },
        m.realtime_av,
        m.display_hz,
        m.process_priority,
        m.cpu_load_percent
    )
}

/// One summary as one line: count, min, p50, p95, p99, max, mean, and the unit.
#[must_use]
pub fn summary_line(label: &str, s: &Summary, unit: &str) -> String {
    format!(
        "  {label:<10} n={:<7} min {:>12.1}  p50 {:>12.1}  p95 {:>12.1}  p99 {:>12.1}  max \
         {:>12.1}  mean {:>12.1}  {unit}",
        s.count, s.min, s.p50, s.p95, s.p99, s.max, s.mean
    )
}

/// A result as text: a heading, one line per repeat, and the selected summary.
#[must_use]
pub fn result_text(r: &BenchResult) -> String {
    let mut text = format!("{}  [gate {:?}, batch {}", r.metric, r.gate, r.batch);
    if let Some(bytes) = r.conditions.get("frame_bytes") {
        text.push_str(&format!(", frame {bytes} B"));
    }
    text.push_str("]\n");
    for (i, repeat) in r.repeats.iter().enumerate() {
        text.push_str(&summary_line(&format!("repeat {}", i + 1), repeat, &r.unit));
        text.push('\n');
    }
    text.push_str(&summary_line("selected", &r.summary, &r.unit));
    text.push('\n');
    text
}

/// The result files in `dir` that do not belong to the run `run_id`: left over from an
/// earlier run, written by another suite under another run ID, or unreadable. Sorted file
/// stems.
#[must_use]
pub fn results_of_other_runs(dir: &Path, run_id: &str) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut others: Vec<String> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json") && path.is_file())
        .filter(|path| !read_result(path).is_ok_and(|result| result.run_id == run_id))
        .filter_map(|path| path.file_stem().and_then(|stem| stem.to_str()).map(str::to_owned))
        .collect();
    others.sort();
    others
}

/// Writes every result to `dir`, stamped with `run_id`, printing each path. Returns false
/// when a file could not be written; the caller must then fail the run.
///
/// Result files of other runs that remain in `dir` are named in a warning: `bench-compare`
/// refuses a directory that holds more than one run, so that a stale file cannot stand in
/// for a benchmark that stopped running. Nothing is deleted.
pub fn write_results(tool: &str, dir: &Path, run_id: &str, results: &[BenchResult]) -> bool {
    let mut ok = true;
    for result in results {
        let mut stamped = result.clone();
        stamped.run_id = run_id.to_owned();
        match write_result(dir, &stamped) {
            Ok(path) => println!("wrote {}", path.display()),
            Err(e) => {
                eprintln!("{tool}: cannot write {}: {e}", result.metric);
                ok = false;
            }
        }
    }
    println!("run ID: {run_id}");
    let others = results_of_other_runs(dir, run_id);
    if !others.is_empty() {
        eprintln!(
            "{tool}: warning: {} holds {} result file(s) that are not part of run {run_id} \
             (first: {}). bench-compare will refuse the directory: use a fresh --out \
             directory, or give every suite of one run the same --run-id.",
            dir.display(),
            others.len(),
            others[0]
        );
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::result::testing::{latency_result, machine};

    #[test]
    fn the_machine_text_names_the_facts_and_the_tree_state() {
        let mut m = machine();
        let text = machine_text(&m);
        for needle in ["Test OS (1.2.3)", "Test CPU, 12 logical cores", "codegen-units 23"] {
            assert!(text.contains(needle), "{needle:?} missing in:\n{text}");
        }
        assert!(!text.contains("cannot become a baseline"));
        m.git_dirty = Some(true);
        assert!(machine_text(&m).contains("(dirty: cannot become a baseline)"));
        m.git_dirty = None;
        assert!(machine_text(&m).contains("(tree state unknown: cannot become a baseline)"));
    }

    #[test]
    fn a_result_is_printed_with_every_repeat_and_its_batch() {
        let mut r = latency_result("M-03.x", 2000.0);
        r.repeats = vec![r.summary, r.summary.scaled(2.0)];
        r.conditions.insert("frame_bytes".into(), "5164".into());
        let text = result_text(&r);
        assert!(text.starts_with("M-03.x  [gate P95, batch 1, frame 5164 B]\n"), "{text}");
        assert_eq!(text.lines().count(), 4, "{text}");
        assert!(text.contains("repeat 2") && text.contains("p95       4000.0"), "{text}");
        assert!(text.contains("selected") && text.contains("ns/msg"), "{text}");
    }

    #[test]
    fn writing_results_reports_failure() {
        let dir = tempfile::tempdir().unwrap();
        let good = latency_result("M-03.ok", 1.0);
        assert!(write_results("test", dir.path(), "run-7", std::slice::from_ref(&good)));
        assert!(dir.path().join("M-03.ok.json").is_file());
        let mut bad = good.clone();
        bad.metric = "../escape".into();
        assert!(!write_results("test", dir.path(), "run-7", &[good, bad]));
    }

    #[test]
    fn results_are_stamped_with_the_run_and_other_runs_are_noticed() {
        let dir = tempfile::tempdir().unwrap();
        let mut unstamped = latency_result("M-03.a", 1.0);
        unstamped.run_id = String::new();
        let b = latency_result("M-03.b", 1.0);
        assert!(write_results("test", dir.path(), "run-7", &[unstamped.clone(), b.clone()]));
        for name in ["M-03.a", "M-03.b"] {
            let written = read_result(&dir.path().join(format!("{name}.json"))).unwrap();
            assert_eq!(written.run_id, "run-7");
        }
        // The caller's results are not modified.
        assert_eq!(unstamped.run_id, "");
        assert!(results_of_other_runs(dir.path(), "run-7").is_empty());

        // A later run of one suite only: the other suite's file is now stale.
        assert!(write_results("test", dir.path(), "run-8", std::slice::from_ref(&b)));
        assert_eq!(results_of_other_runs(dir.path(), "run-8"), ["M-03.a"]);
        // Unreadable files are not part of any run; other files are not results.
        std::fs::write(dir.path().join("broken.json"), "{").unwrap();
        std::fs::write(dir.path().join("notes.txt"), "hello").unwrap();
        assert_eq!(results_of_other_runs(dir.path(), "run-8"), ["M-03.a", "broken"]);
        assert!(results_of_other_runs(&dir.path().join("absent"), "run-8").is_empty());
    }
}

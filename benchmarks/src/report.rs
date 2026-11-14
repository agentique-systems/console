//! Console output shared by the result-writing bench targets (spec §2.4: measurements are
//! reported with their machine and conditions).

use std::path::Path;

use crate::latency::Summary;
use crate::machine::MachineInfo;
use crate::result::{BenchResult, write_result};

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

/// Writes every result to `dir`, printing each path. Returns false when a file could not be
/// written; the caller must then fail the run.
pub fn write_results(tool: &str, dir: &Path, results: &[BenchResult]) -> bool {
    let mut ok = true;
    for result in results {
        match write_result(dir, result) {
            Ok(path) => println!("wrote {}", path.display()),
            Err(e) => {
                eprintln!("{tool}: cannot write {}: {e}", result.metric);
                ok = false;
            }
        }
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
        assert!(write_results("test", dir.path(), std::slice::from_ref(&good)));
        assert!(dir.path().join("M-03.ok.json").is_file());
        let mut bad = good.clone();
        bad.metric = "../escape".into();
        assert!(!write_results("test", dir.path(), &[good, bad]));
    }
}

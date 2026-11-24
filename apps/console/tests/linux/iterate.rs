//! Scenario B on the Linux desktop (spec §3.6, §3.7, §18 Scenario B, F-024, F-025, F-027): the
//! checks of `tests/workbench.ps1 -Scenario B`, with bash for PowerShell, read through AT-SPI.
//!
//! A fixture crate with a failing test. `cargo test` fails in a cell; the cell is edited in place
//! to `cargo test parser` and run again (F2, Enter): the same cell shows the new run with a
//! higher execution number; "1 earlier run" opens the run history, and one click on the earlier
//! run shows it with its full output; Alt+Shift+C compares the two runs side by side and as a
//! diff. Then the notes: Alt+Shift+B inserts a Markdown cell that is edited at once and
//! rendered, F2 edits it again, Ctrl+Shift+PageUp moves it above the command, Alt+Shift+A
//! inserts another above it. Screenshots `b-1-history` … `b-5-notes-moved`.

use super::desktop::Kind;
use super::driver::{Driver, starting, wait_for, wait_until};
use super::rich::shown;

const MANIFEST: &str =
    "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n";

const LIB: &str = r#"/// Reads a number.
pub fn parse(text: &str) -> Option<u32> {
    text.trim().parse().ok()
}

/// Adds two numbers.
pub fn add(a: u32, b: u32) -> u32 {
    a + b
}

#[cfg(test)]
mod tests {
    #[test]
    fn parser_reads_a_number() {
        assert_eq!(super::parse(" 42 "), Some(42));
    }

    #[test]
    fn parser_refuses_words() {
        assert_eq!(super::parse("x"), None);
    }

    #[test]
    fn adds() {
        assert_eq!(super::add(2, 2), 5, "a test that fails on purpose");
    }
}
"#;

/// Runs Scenario B; returns the number of failed checks (0: all passed).
pub(crate) fn run(d: &mut Driver) -> usize {
    if d.desktop.kind == Kind::Sway {
        println!("SKIP: Scenario B runs on X11");
        return 0;
    }
    let fixture = d.setup.repo.join("fixture");
    let wrote = std::fs::create_dir_all(fixture.join("src"))
        .and_then(|()| std::fs::write(fixture.join("Cargo.toml"), MANIFEST))
        .and_then(|()| std::fs::write(fixture.join("src").join("lib.rs"), LIB));
    if wrote.is_err() || !d.start() {
        d.check("B", "the fixture and the window", false, "");
        return d.finish();
    }
    scenario_b(d, &fixture.display().to_string());
    d.finish()
}

/// The execution number of a header label `run <n>, …`.
fn number(label: &str) -> i64 {
    label
        .strip_prefix("run ")
        .and_then(|rest| rest.split(',').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or(-1)
}

/// The Markdown cells of the window: cell, name, top; the topmost first.
fn notes(d: &Driver) -> Vec<(String, String, i32)> {
    let mut found: Vec<(String, String, i32)> = d
        .matching(None, |id| id.starts_with("console.cell.") && id.ends_with(".markdown"))
        .into_iter()
        .filter_map(|node| {
            let cell = node.id.strip_prefix("console.cell.")?.strip_suffix(".markdown")?;
            Some((cell.to_owned(), node.name.clone(), d.rect(&node)?.y))
        })
        .collect();
    found.sort_by_key(|note| note.2);
    found
}

/// The ids of the cells' editors in the window, `console.cell.<cell>.editor`.
fn cell_editors(d: &Driver) -> Vec<String> {
    d.matching(None, |id| {
        id.strip_prefix("console.cell.")
            .and_then(|rest| rest.strip_suffix(".editor"))
            .is_some_and(|cell| !cell.contains('.'))
    })
    .into_iter()
    .map(|node| node.id)
    .collect()
}

fn names_of(notes: &[(String, String, i32)]) -> String {
    notes.iter().map(|n| n.1.clone()).collect::<Vec<_>>().join(" | ")
}

fn scenario_b(d: &mut Driver, fixture: &str) {
    let pane = wait_for(180, || {
        let panes = d.panes();
        (panes.len() == 1 && panes[0].header.contains("bash") && !starting(&panes[0].header))
            .then(|| panes[0].id.clone())
    });
    d.check("B", "the default view shows one bash notebook", pane.is_some(), d.pane_headers());
    let Some(pane) = pane else { return };
    let pane = pane.as_str();

    // The kernel finds the builder's toolchain, and works in the fixture.
    let mut exports = Vec::new();
    for name in ["PATH", "CARGO_HOME", "RUSTUP_HOME"] {
        if let Ok(value) = std::env::var(name) {
            exports.push(format!("export {name}='{value}'"));
        }
    }
    let found = d.run_in(Some(pane), &exports.join("; "), 60);
    d.check(
        "B",
        "the notebook's kernel is given the builder's toolchain",
        found.as_ref().is_some_and(|h| h.is("succeeded")),
        found.map(|h| h.label).unwrap_or_default(),
    );
    let ready = d.run_in(Some(pane), &format!("cd '{fixture}'"), 60);
    d.check(
        "B",
        "the notebook works in the fixture crate",
        ready.as_ref().is_some_and(|h| h.is("succeeded")),
        ready.map(|h| h.label).unwrap_or_default(),
    );

    // 1. `cargo test` fails.
    let failed = d.run_in(Some(pane), "cargo test", 600);
    d.check(
        "B",
        "cargo test fails: one test fails on purpose",
        failed.as_ref().is_some_and(|h| h.label.contains("failed, exit code 101")),
        failed.as_ref().map(|h| h.label.clone()).unwrap_or_default(),
    );
    let Some(failed) = failed else {
        d.shot("b-0-failed");
        return;
    };
    let cell = failed.cell.clone();
    let first = number(&failed.label);
    let header_id = format!("console.cell.{cell}.header");
    let has_keyboard = |d: &Driver| d.by_id(&header_id).is_some_and(|h| h.focused());
    let label_of = |d: &Driver| d.headers(Some(pane)).into_iter().find(|h| h.cell == cell);

    // 2. Edited in place to `cargo test parser` and run in the same cell, by keyboard: Ctrl+Up
    // from the input editor gives the last cell the keyboard, F2, the text, Enter.
    d.focus_editor(pane);
    d.keys("ctrl+Up");
    let current = wait_until(10, || has_keyboard(d));
    d.check("B", "Ctrl+Up gives the cell the keyboard", current, d.focused_id());
    d.keys("F2");
    let editor = wait_for(10, || d.by_id(&format!("console.cell.{cell}.editor")));
    d.check("B", "F2 opens the cell's editor in place", editor.is_some(), "");
    d.keys("End");
    d.type_text(" parser");
    d.keys("Return");
    let rerun = wait_for(600, || {
        label_of(d).filter(|h| h.label.contains("command: \"cargo test parser\"") && !h.busy())
    });
    d.check(
        "B",
        "the same cell shows the new run, and it succeeded",
        rerun.as_ref().is_some_and(|h| h.is("succeeded")),
        rerun.as_ref().map(|h| h.label.clone()).unwrap_or_default(),
    );
    let second = rerun.as_ref().map_or(-1, |h| number(&h.label));
    d.check(
        "B",
        "with a higher execution number",
        second > first && first > 0,
        format!("[{first}] then [{second}]"),
    );
    d.check(
        "B",
        "the earlier run is kept: \"1 earlier run\"",
        rerun.as_ref().is_some_and(|h| h.label.contains("1 earlier run")),
        rerun.as_ref().map(|h| h.label.clone()).unwrap_or_default(),
    );
    let cargo_cells =
        d.headers(Some(pane)).iter().filter(|h| h.label.contains("command: \"cargo test")).count();
    d.check(
        "B",
        "no new cell: the run was in place",
        cargo_cells == 1,
        format!("{cargo_cells} cargo cells"),
    );

    // 3. The run history (Ctrl+Up to the cell, Ctrl+Shift+H); one click on a run shows it with
    // its output.
    d.check(
        "B",
        "\"1 earlier run\" is a button that opens the run history",
        d.by_id(&format!("console.cell.{cell}.action.history")).is_some(),
        "",
    );
    d.focus_editor(pane);
    d.keys("ctrl+Up");
    wait_until(10, || has_keyboard(d));
    d.keys("ctrl+shift+h");
    let run_prefix = format!("console.cell.{cell}.run.");
    let rows = wait_for(10, || {
        let rows = d.matching(Some(pane), |id| {
            id.strip_prefix(&run_prefix).is_some_and(|rest| !rest.contains('.'))
        });
        (rows.len() >= 2).then_some(rows)
    });
    let names: Vec<String> = rows.iter().flatten().map(|r| r.name.clone()).collect();
    d.check(
        "B",
        "the run history lists both runs, latest first, with number, status, duration and time",
        names.len() == 2
            && names[0].starts_with(&format!("run {second}, succeeded, "))
            && names[0].contains("started ")
            && names[0].contains("latest")
            && names[1].starts_with(&format!("run {first}, failed, exit code 101, "))
            && names[1].contains("started "),
        names.join(" | "),
    );
    if let Some(rows) = &rows {
        d.click(&rows[1]);
    }
    let earlier = wait_for(10, || label_of(d).filter(|h| h.label.contains("showing run 1 of 2")));
    d.check(
        "B",
        "one click shows the earlier run in the cell, with the text it ran",
        earlier.as_ref().is_some_and(|h| {
            h.label.starts_with(&format!("run {first}, failed"))
                && h.label.ends_with("command: \"cargo test\"")
        }),
        earlier.as_ref().map(|h| h.label.clone()).unwrap_or_default(),
    );
    let output = wait_for(30, || {
        let text = d.outputs_of(Some(pane), &cell);
        text.contains("test result: FAILED").then_some(text)
    });
    d.check(
        "B",
        "the earlier run's whole output is there: the failing test and the result",
        output
            .as_ref()
            .is_some_and(|o| o.contains("tests::adds") && o.contains("test result: FAILED")),
        format!("{} characters", output.as_ref().map_or(0, String::len)),
    );
    d.shot("b-1-history");

    // 4. The two runs compared: side by side, then as a diff.
    d.keys("alt+shift+c");
    let summary = wait_for(30, || {
        let node = d.by_id("console.pane.compare.summary")?;
        let text = shown(d, &node);
        text.contains("only in").then_some(text)
    });
    d.check(
        "B",
        "Alt+Shift+C compares the earlier run with the later one",
        summary.is_some(),
        summary.unwrap_or_default(),
    );
    let side = |d: &Driver, part: &str| {
        d.by_id(&format!("console.pane.compare.{part}")).map(|n| shown(d, &n)).unwrap_or_default()
    };
    let (old, new) = (side(d, "old"), side(d, "new"));
    d.check(
        "B",
        "side by side: the failing run beside the passing one",
        old.contains("FAILED") && new.contains("test result: ok"),
        format!("left: {} characters, right: {}", old.len(), new.len()),
    );
    d.shot("b-2-compare");
    d.click_id("console.pane.compare.unified", 10);
    let diff = wait_for(10, || {
        let text = side(d, "diff");
        let marked = |sign: char| text.lines().any(|line| line.starts_with(&format!("{sign} ")));
        (marked('-') && marked('+')).then_some(text)
    });
    d.check(
        "B",
        "and as a diff: removed and added lines marked",
        diff.is_some(),
        format!("{} characters", diff.as_ref().map_or(0, String::len)),
    );
    d.shot("b-3-diff");
    d.keys("Escape");
    d.check(
        "B",
        "Escape closes the comparison",
        wait_until(10, || d.by_id("console.pane.compare").is_none()),
        "",
    );

    // 5. Notes: inserted from the input editor, edited at once, rendered.
    d.focus_editor(pane);
    d.keys("alt+shift+b");
    let note_editor = wait_for(10, || cell_editors(d).into_iter().next());
    d.check("B", "Alt+Shift+B inserts a note and opens its editor", note_editor.is_some(), "");
    d.type_text("# Deploy notes");
    d.keys("shift+Return");
    d.type_text(
        "Run **after** the [docs](https://example.com) and <b>raw</b> ![a cat](https://example.com/cat.png)",
    );
    d.keys("Return");
    let note = wait_for(10, || notes(d).into_iter().find(|n| n.1 == "note: Deploy notes"));
    d.check("B", "the note is rendered: named by its heading", note.is_some(), names_of(&notes(d)));
    let rows_text = |d: &Driver, cell: &str| {
        let prefix = format!("console.cell.{cell}.markdown.");
        d.matching(None, |id| {
            id.strip_prefix(&prefix).is_some_and(|rest| rest.chars().all(|c| c.is_ascii_digit()))
        })
        .iter()
        .map(|n| shown(d, n))
        .collect::<Vec<_>>()
        .join("\n")
    };
    if let Some(note) = &note {
        let heading = d.by_id(&format!("console.cell.{}.markdown.0", note.0));
        d.check(
            "B",
            "its first row is the heading",
            heading.as_ref().is_some_and(|h| h.name == "Deploy notes"),
            heading.map(|h| format!("role {} {}", h.role, h.name)).unwrap_or_default(),
        );
        let text = rows_text(d, &note.0);
        d.check(
            "B",
            "raw HTML is text, the image is its alt text, nothing is loaded",
            text.contains("<b>raw</b>")
                && text.contains("[image: a cat]")
                && !text.contains("cat.png"),
            text.clone(),
        );
        let link_prefix = format!("console.cell.{}.link.", note.0);
        let link = d.matching(None, |id| id.starts_with(&link_prefix)).into_iter().next();
        // AT-SPI's role LINK is 88.
        d.check(
            "B",
            "the link is a link named by its text",
            link.as_ref().is_some_and(|l| l.name == "docs" && l.role == 88),
            link.map(|l| format!("role {} {}", l.role, l.name)).unwrap_or_default(),
        );
    }
    d.shot("b-4-markdown");

    // F2 edits the note again (it has the keyboard): a line more.
    d.keys("F2");
    wait_for(10, || cell_editors(d).into_iter().next());
    d.keys("ctrl+End");
    d.keys("shift+Return");
    d.type_text("Edited in place.");
    d.keys("Return");
    let edited = wait_for(10, || {
        let cell = &note.as_ref()?.0;
        Some(rows_text(d, cell)).filter(|t| t.contains("Edited in place."))
    });
    d.check("B", "F2 edits the note in place", edited.is_some(), "");

    // Ctrl+Shift+PageUp moves it above the command; Alt+Shift+A inserts a note above it.
    d.keys("ctrl+shift+Prior");
    let moved = wait_for(10, || {
        let n = notes(d).into_iter().find(|n| n.1 == "note: Deploy notes")?;
        let h = d.rect(&d.by_id(&header_id)?)?;
        (n.2 < h.y).then_some(n)
    });
    d.check("B", "Ctrl+Shift+PageUp moves the note above the command", moved.is_some(), "");
    d.keys("alt+shift+a");
    wait_for(10, || cell_editors(d).into_iter().next());
    d.type_text("Top note");
    d.keys("Return");
    let order = wait_for(10, || {
        let all = notes(d);
        (all.len() >= 2 && all[0].1 == "note: Top note" && all[1].1 == "note: Deploy notes")
            .then_some(all)
    });
    d.check("B", "Alt+Shift+A inserts a note above it", order.is_some(), names_of(&notes(d)));
    d.shot("b-5-notes-moved");
}

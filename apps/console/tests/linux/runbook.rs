//! Scenario I on the Linux desktop (spec §3.6, §3.7, §12.2, §18 Scenario I): the checks of
//! `tests/scenarios.ps1 -Scenario I`, read through AT-SPI.
//!
//! `console runbook open deploy.md`, typed in the window's bash kernel, opens a runbook of
//! headings, notes and three `pwsh` blocks in a view of its own, which the window shows by
//! itself; nothing has run. Run all (Alt+Shift+R) lists the three commands in a dialog first;
//! confirmed, they run in order (PowerShell 7 on the farm's image) and the batch stops at the
//! second, which fails; the third never runs, and the window says where it stopped. The
//! notebook exported again holds the same blocks. Screenshots `i-1-open`, `i-2-confirm`,
//! `i-3-stopped`.

use super::desktop::Kind;
use super::driver::{Driver, starting, wait_for, wait_until};

/// Runs Scenario I; returns the number of failed checks (0: all passed).
pub(crate) fn run(d: &mut Driver) -> usize {
    if d.desktop.kind == Kind::Sway {
        println!("SKIP: Scenario I runs on X11");
        return 0;
    }
    if !d.start() {
        d.check("I", "the window opens", false, "no window or no accessibility tree");
        return d.finish();
    }
    scenario_i(d);
    d.finish()
}

fn scenario_i(d: &mut Driver) {
    let header = wait_for(180, || {
        let name = d.name_of("console.pane.header");
        (name.contains("bash") && !starting(&name)).then_some(name)
    });
    d.check("I", "a notebook opens with the default profile's kernel", header.is_some(), "");
    if header.is_none() {
        return;
    }
    let work = d.setup.out.join("i");
    let _ = std::fs::create_dir_all(&work);
    let file = work.join("deploy.md");
    let fence = "```";
    // The first command is padded: the confirmation must show what follows the padding.
    let cmds = [
        format!("Write-Output first-step{}; Write-Output padded-tail", " ".repeat(20)),
        "sh -c 'exit 3'".to_owned(),
        "Write-Output never-runs".to_owned(),
    ];
    let text = format!(
        "# Deploy\n\nThree steps; the second fails.\n\n## Check\n\n{fence}pwsh\n{}\n{fence}\n\nThen:\n\n{fence}pwsh\n{}\n{fence}\n\n{fence}pwsh\n{}\n{fence}\n",
        cmds[0], cmds[1], cmds[2]
    );
    let _ = std::fs::write(&file, text);
    let cli = d.setup.exe.with_file_name("console");
    let channel = d.setup.channel.clone();

    // Opened from the window's own kernel: the window shows the new view by itself.
    wait_until(15, || d.editor_focused(None));
    d.type_text(&format!(
        "'{}' --channel {channel} runbook open '{}'",
        cli.display(),
        file.display()
    ));
    d.keys("Return");
    let header = wait_for(60, || {
        let name = d.name_of("console.pane.header");
        name.contains("Deploy").then_some(name)
    });
    d.check(
        "I",
        "the window shows the runbook in a view of its own",
        header.is_some(),
        header.unwrap_or_default(),
    );
    super::driver::pause(2000);
    let windows = std::process::Command::new("pgrep")
        .args(["-c", "-x", "console-gui"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default();
    d.check(
        "I",
        "inside a kernel console runbook open starts no other window",
        windows == "1",
        format!("{windows} window process(es)"),
    );
    let imported = wait_for(30, || {
        let all: Vec<_> = cmds.iter().map(|c| d.header_of(None, c)).collect();
        all.iter()
            .all(|h| {
                h.as_ref().is_some_and(|h| h.label.starts_with("not run, imported from a runbook"))
            })
            .then_some(all)
    });
    let labels: Vec<String> =
        cmds.iter().map(|c| d.header_of(None, c).map(|h| h.label).unwrap_or_default()).collect();
    d.check(
        "I",
        "three command cells, imported, none run (nothing ran on open)",
        imported.is_some(),
        labels.join(" | "),
    );
    d.shot("i-1-open");

    // Run all lists the commands first.
    d.keys("alt+shift+r");
    let title = wait_for(20, || {
        let t = d.name_of("console.dialog.title");
        t.contains("Run all").then_some(t)
    });
    d.check(
        "I",
        "Run all asks first",
        title.as_deref() == Some("Run all: 3 commands?"),
        title.unwrap_or_default(),
    );
    let listed: Vec<String> =
        (0..3).map(|n| d.name_of(&format!("console.dialog.commands.{n}"))).collect();
    let padded = "Write-Output first-step\u{27E8}20 spaces\u{27E9}; Write-Output padded-tail";
    let expected = [format!("1. {padded}"), format!("2. {}", cmds[1]), format!("3. {}", cmds[2])];
    d.check(
        "I",
        "the dialog lists the three commands, in order, the padded one whole with its padding counted",
        listed == expected,
        listed.join("|"),
    );
    let ran = cmds
        .iter()
        .filter(|c| d.header_of(None, c).is_some_and(|h| !h.label.starts_with("not run")))
        .count();
    d.check("I", "nothing runs before the confirmation", ran == 0, format!("{ran} ran"));
    d.shot("i-2-confirm");

    // Confirmed: in order, and the batch stops at the first failure.
    d.keys("Return");
    let failed = wait_for(180, || d.header_of(None, &cmds[1]).filter(|h| h.is("failed")));
    d.check(
        "I",
        "the second command fails with exit code 3",
        failed.as_ref().is_some_and(|h| h.label.contains("exit code 3")),
        failed.map(|h| h.label).unwrap_or_default(),
    );
    let first = d.header_of(None, &cmds[0]);
    d.check(
        "I",
        "the first command succeeded, marked as from a runbook",
        first.as_ref().is_some_and(|h| h.is("succeeded") && h.label.contains("from a runbook")),
        first.map(|h| h.label).unwrap_or_default(),
    );
    let third = d.header_of(None, &cmds[2]);
    d.check(
        "I",
        "the batch stopped: the third command never ran",
        third.as_ref().is_some_and(|h| h.label.starts_with("not run")),
        third.map(|h| h.label).unwrap_or_default(),
    );
    let toast = wait_for(20, || {
        let t = d.name_of("console.toast");
        t.contains("stopped at command 2 of 3").then_some(t)
    });
    d.check("I", "the window says where it stopped", toast.is_some(), toast.unwrap_or_default());
    d.shot("i-3-stopped");

    // Exported (by the CLI in the runbook's own kernel, PowerShell), it holds the same three
    // blocks. The keyboard is on the cell where the batch stopped: back to the input editor.
    if let Some(pane) = d.panes().first().map(|p| p.id.clone()) {
        d.focus_editor(&pane);
    }
    let exported = work.join("exported.md");
    let export = d.run_in(
        None,
        &format!(
            "& '{}' --channel {channel} runbook export Deploy '{}'",
            cli.display(),
            exported.display()
        ),
        90,
    );
    let text = std::fs::read_to_string(&exported).unwrap_or_default();
    let blocks =
        cmds.iter().filter(|c| text.contains(&format!("{fence}pwsh\n{c}\n{fence}"))).count();
    d.check(
        "I",
        "the export holds the notes and the three blocks",
        blocks == 3 && text.contains("# Deploy"),
        format!("{}; {blocks} blocks", export.map(|h| h.label).unwrap_or_default()),
    );
}

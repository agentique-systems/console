//! The workbench on Linux (the checks of `tests/workbench.ps1`, with bash and PowerShell 7 for
//! PowerShell and Git Bash; spec §3.1, §3.9, §3.10, §8.3, §10.4, §12.2; Scenarios L, M, the
//! keyboard-only walk, W and H's window part).
//!
//! * **S** side by side: Ctrl+Shift+N, "PowerShell": a second notebook to the right of bash; a
//!   command runs in each; Alt+Left / Alt+Right move the focus between them.
//! * **C** a program's clipboard write (OSC 52): a bash `printf` asks first in a bar that takes
//!   no focus; Alt+A and a command typed ahead go to the editor and answer nothing; Shift+F6
//!   reaches the bar, Tab and Enter deny; a PowerShell write asks, assistive technology's
//!   default action and a click on Allow within the grace time answer nothing, a click after it
//!   allows once for the kernel session, the window writes CLIPBOARD, and the next write goes
//!   without asking. CLIPBOARD is read back from the X server after each step.
//! * **R** resize by keyboard: Alt+Shift+Right widens the focused pane.
//! * **M** `exit` in bash, then Restart kernel: a "Kernel restarted" cell, run numbers from 1,
//!   the last working directory, earlier cells kept.
//! * **C2** the restarted kernel asks again from a running program: Ctrl+Shift+F6 reaches the
//!   question, Alt+A allows.
//! * **L** a second view shows the PowerShell notebook too; closing the first view lists bash as
//!   exclusive (Keep running / End) and PowerShell as unaffected; Keep running detaches bash.
//! * **P** the closed view is reopened, the PowerShell pane focused, the window closed and opened
//!   again: the same view, panes, widths and focused pane.
//! * **K** the keyboard alone: the command palette, a workspace and a view from it, notebooks
//!   with two profiles, a split, focus moves, a resize, a command, a running program entered
//!   and left, "Send the next key to the program", a view closed through its dialog, a keymap
//!   file's notice and keys.
//! * **W** (a run of its own) the realistic workflow: an API server, a test loop, a plain shell
//!   and notes in four notebooks, across a close and reopen of the window and a kill of the
//!   daemon.
//! * **H** (a run of its own) a flood of `CONSOLE_FLOOD_MB` MB with typing in another notebook,
//!   twice: with the session's assistive technology off, then on; then the collapsed cell,
//!   "earlier output removed", and search near the end.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use console_platform::dirs::Dirs;
use console_protocol::Channel;

use super::driver::{CLIPBOARD_GRACE_MS, Driver, Header, pause, starting, wait_for, wait_until};
use super::frames;
use super::procs;
use super::x11::{SelectionOwner, X11, differing, differing_box};

/// The test loop of Scenario W, and how many ticks it makes.
pub(crate) const W_LOOP: &str = "python3 loop.py 200";
/// The ticks of Scenario W's loop.
const W_TICKS: usize = 200;

/// Runs `scenario` ("" for the workbench scenarios, "W", "H"); returns the failed checks.
pub(crate) fn run(d: &mut Driver, scenario: &str, flood_mb: u64) -> usize {
    let repo = d.setup.repo.clone();
    let _ = std::fs::create_dir_all(&repo);
    let git = std::process::Command::new("git").args(["init", "-q"]).arg(&repo).status();
    if !git.is_ok_and(|status| status.success()) {
        d.check("S", "git init of the scenario's repository", false, "");
        return d.finish();
    }
    match scenario {
        "W" => workflow(d),
        "H" => flood(d, flood_mb),
        _ => workbench(d),
    }
    d.finish()
}

fn label(header: &Option<Header>) -> String {
    header.as_ref().map_or_else(|| "(none)".to_owned(), |h| h.label.clone())
}

/// The first pane once its kernel (named `shell` in its header) is up.
fn first_pane(d: &Driver, shell: &str) -> Option<String> {
    wait_for(180, || {
        let panes = d.panes();
        (panes.len() == 1 && panes[0].header.contains(shell) && !starting(&panes[0].header))
            .then(|| panes[0].id.clone())
    })
}

/// Opens a notebook of the profile whose name contains `profile` with Ctrl+Shift+N; returns its
/// pane once its kernel (`shell`) is up.
fn new_notebook(d: &Driver, known: &[&str], profile: &str, shell: &str) -> Option<String> {
    d.keys("ctrl+shift+n");
    wait_until(10, || d.by_id("console.dialog").is_some());
    if !d.choose_profile(profile) {
        d.keys("Escape");
        return None;
    }
    d.wait_new_pane(known, shell, 180).map(|pane| pane.id)
}

// ---- the workbench scenarios ------------------------------------------------------------------

fn workbench(d: &mut Driver) {
    if !d.start() {
        d.check("S", "the window opens", false, "");
        return;
    }
    let repo = d.setup.repo.display().to_string();
    let Some(bash) = first_pane(d, "bash") else {
        d.check("S", "the default view shows one bash notebook", false, d.pane_headers());
        return;
    };
    d.check("S", "the default view shows one bash notebook", true, d.pane_headers());
    let no_split = d.by_id(&format!("console.pane.{bash}.close")).is_none()
        && d.matching(None, |id| id.starts_with("console.split.")).is_empty();
    d.check("S", "a one-pane view shows no split UI", no_split, "");
    let main = d.view_named("Main");
    let workspace = d
        .matching(None, |id| {
            id.strip_prefix("console.sidebar.workspace.").is_some_and(|rest| !rest.contains('.'))
        })
        .into_iter()
        .next();
    d.check(
        "S",
        "the sidebar lists the workspace and its view",
        main.is_some() && workspace.is_some(),
        "",
    );
    d.shot("w-0-open");

    // ---- S
    wait_until(15, || d.editor_focused(Some(&bash)));
    let cd = d.run_in(Some(&bash), &format!("cd '{repo}'"), 60);
    d.check("S", "bash runs a command", cd.as_ref().is_some_and(|h| h.is("succeeded")), label(&cd));
    d.keys("ctrl+shift+n");
    let dialog = wait_for(10, || d.by_id("console.dialog"));
    d.check("S", "Ctrl+Shift+N asks for the profile", dialog.is_some(), "");
    let offered = wait_for(10, || {
        d.matching(None, |id| id.starts_with("console.dialog.profile."))
            .into_iter()
            .find(|button| button.name == "PowerShell")
    });
    let names: Vec<String> = d
        .matching(None, |id| id.starts_with("console.dialog.profile."))
        .into_iter()
        .map(|b| b.name)
        .collect();
    d.check("S", "PowerShell is offered", offered.is_some(), names.join(", "));
    if let Some(button) = &offered {
        d.click(button);
    }
    let two = wait_for(180, || {
        let panes = d.panes();
        (panes.len() == 2 && panes[1].header.contains("pwsh") && !starting(&panes[1].header))
            .then_some(panes)
    });
    d.check("S", "a PowerShell notebook opens to the right", two.is_some(), d.pane_headers());
    let Some(two) = two else {
        d.shot("w-1-failed");
        return;
    };
    let pwsh = two[1].id.clone();
    d.check(
        "S",
        "the two panes are side by side",
        two[1].rect.x >= two[0].rect.right() - 2,
        format!("{} | {}", two[0].rect, two[1].rect),
    );
    d.check(
        "S",
        "the new notebook has the focus",
        wait_until(15, || d.editor_focused(Some(&pwsh))),
        d.focused_id(),
    );
    let echo = d.run_in(Some(&pwsh), "Write-Output hello-from-pwsh", 60);
    let echoed = echo.as_ref().and_then(|h| {
        wait_for(15, || d.output_of(Some(&pwsh), &h.cell).filter(|o| o.contains("hello-from-pwsh")))
    });
    d.check("S", "PowerShell runs a command", echoed.is_some(), label(&echo));
    d.keys("alt+Left");
    d.check(
        "S",
        "Alt+Left moves the focus to bash",
        wait_until(10, || d.editor_focused(Some(&bash))),
        d.focused_id(),
    );
    let version = d.run_in(Some(&bash), "echo \"bash-$BASH_VERSION\"", 60);
    let shown = version.as_ref().and_then(|h| {
        wait_for(15, || d.output_of(Some(&bash), &h.cell).filter(|o| o.contains("bash-5")))
    });
    d.check("S", "bash runs a command beside it", shown.is_some(), label(&version));
    d.keys("alt+Right");
    d.check(
        "S",
        "Alt+Right moves the focus back",
        wait_until(10, || d.editor_focused(Some(&pwsh))),
        d.focused_id(),
    );
    d.shot("w-1-side-by-side");

    clipboard(d, &bash, &pwsh);
    resize(d, &bash);
    restart(d, &bash, &repo);
    clipboard_live(d, &bash);
    let (Some(main), Some(workspace)) = (main, workspace) else { return };
    let workspace = workspace.id["console.sidebar.workspace.".len()..].to_owned();
    close_view(d, &pwsh, &main, &workspace);
    persistence(d, &bash, &pwsh, &main, &workspace);
    keyboard_walk(d);
}

/// CLIPBOARD as another application reads it.
fn clipboard_text() -> String {
    match X11::connect().and_then(|x| x.selection("CLIPBOARD")) {
        Ok(Some(text)) => text.trim_end_matches(['\r', '\n']).to_owned(),
        Ok(None) => "(no owner)".to_owned(),
        Err(error) => format!("(unreadable: {error:#})"),
    }
}

fn question_part(d: &Driver, part: &str) -> String {
    d.name_of(&format!("console.clipboard-question.{part}"))
}

fn question_focused(d: &Driver) -> bool {
    d.by_id("console.clipboard-question").is_some_and(|bar| bar.focused())
}

/// Moves the focus region by region (Shift+F6) until a question has it, then waits out the
/// question's grace time.
fn focus_question(d: &Driver) -> bool {
    for _ in 0..6 {
        if question_focused(d) {
            break;
        }
        d.keys("shift+F6");
        pause(300);
    }
    let focused = question_focused(d);
    pause(CLIPBOARD_GRACE_MS + 500);
    focused
}

/// A bash command that writes `text` to the clipboard through OSC 52.
fn bash_write(text: &str) -> String {
    format!("printf '\\e]52;c;%s\\a' \"$(printf {text} | base64)\"")
}

/// A PowerShell command that writes `text` to the clipboard through OSC 52.
fn pwsh_write(text: &str) -> String {
    format!(
        "[Console]::Out.Write([char]27 + ']52;c;' + [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes('{text}')) + [char]7)"
    )
}

fn clipboard(d: &mut Driver, bash: &str, pwsh: &str) {
    // Another application owns CLIPBOARD with a sentinel until the window takes it.
    let sentinel = SelectionOwner::new("CLIPBOARD", "ck-sentinel");
    if let Err(error) = &sentinel {
        d.log(format!("the sentinel could not own CLIPBOARD: {error:#}"));
    }
    d.keys("alt+Left");
    wait_until(10, || d.editor_focused(Some(bash)));
    d.type_text(&bash_write("ck-clip-deny"));
    d.keys("Return");
    let asked = wait_until(30, || question_part(d, "text").contains("ck-clip-deny"));
    d.check(
        "C",
        "a bash write asks first, in a bar showing its text",
        asked,
        format!("{} | {}", question_part(d, "headline"), question_part(d, "text")),
    );
    d.check(
        "C",
        "the bar names the notebook and never calls the command the asker",
        question_part(d, "headline").starts_with("A program in "),
        question_part(d, "headline"),
    );
    let allow = d.by_id("console.clipboard-question.allow");
    let offered = d.by_id("console.clipboard-question.deny").is_some()
        && allow.as_ref().is_some_and(|a| a.name.starts_with("Allow once for this kernel session"));
    d.check(
        "C",
        "Deny and \"Allow once for this kernel session (Alt+A)\" are offered",
        offered,
        allow.map(|a| a.name).unwrap_or_default(),
    );
    d.check(
        "C",
        "the bar takes no focus: the editor keeps it",
        d.editor_focused(Some(bash)),
        d.focused_id(),
    );
    d.check(
        "C",
        "nothing is written before the answer",
        clipboard_text() == "ck-sentinel",
        clipboard_text(),
    );
    d.shot("c-1-asked");
    d.keys("alt+a");
    d.type_text("echo ck-typed-ahead");
    d.keys("Return");
    d.check(
        "C",
        "type-ahead goes to the editor: its command ran",
        wait_until(30, || d.header_of(Some(bash), "echo ck-typed-ahead").is_some()),
        "",
    );
    d.check(
        "C",
        "and answers nothing: the question waits, nothing is written",
        d.by_id("console.clipboard-question").is_some() && clipboard_text() == "ck-sentinel",
        clipboard_text(),
    );
    d.check("C", "Shift+F6 reaches the question", focus_question(d), d.focused_id());
    d.keys("Tab");
    d.check(
        "C",
        "Tab on the question answers nothing and keeps the focus",
        question_focused(d),
        d.focused_id(),
    );
    d.keys("Return");
    d.check(
        "C",
        "Tab, Enter on the focused question: Deny, and the bar closes",
        wait_until(10, || d.by_id("console.clipboard-question").is_none()),
        "",
    );
    pause(2000);
    d.check(
        "C",
        "denied: the clipboard is unchanged",
        clipboard_text() == "ck-sentinel",
        clipboard_text(),
    );
    wait_until(10, || d.editor_focused(Some(bash)));
    d.type_text(&bash_write("ck-clip-again"));
    d.keys("Return");
    let again = wait_until(6, || d.by_id("console.clipboard-question").is_some());
    d.check("C", "a denied kernel session is not asked again", !again, question_part(d, "text"));
    d.check(
        "C",
        "and its writes change nothing",
        clipboard_text() == "ck-sentinel",
        clipboard_text(),
    );

    d.keys("alt+Right");
    wait_until(10, || d.editor_focused(Some(pwsh)));
    d.type_text(&pwsh_write("ck-clip-allow"));
    d.keys("Return");
    let asked = wait_until(30, || question_part(d, "text").contains("ck-clip-allow"));
    let seen = Instant::now();
    d.check(
        "C",
        "a PowerShell write asks first",
        asked,
        format!("{} | {}", question_part(d, "headline"), question_part(d, "text")),
    );
    let invoked = d.by_id("console.clipboard-question.allow").and_then(|allow| d.invoke(&allow));
    d.click_id("console.clipboard-question.allow", 10);
    let clicked_after = seen.elapsed().as_millis();
    pause(1000);
    d.check(
        "C",
        "Allow offers assistive technology its default action (AT-SPI DoAction)",
        invoked.is_some(),
        format!("{invoked:?}"),
    );
    d.check(
        "C",
        "an action and a click on Allow within the grace time answer nothing",
        d.by_id("console.clipboard-question").is_some() && clipboard_text() == "ck-sentinel",
        format!("clicked {clicked_after} ms after the bar was seen; {}", clipboard_text()),
    );
    d.check("C", "a click on the bar moves no focus", d.editor_focused(Some(pwsh)), d.focused_id());
    d.shot("c-2-asked");
    pause(CLIPBOARD_GRACE_MS + 500);
    d.click_id("console.clipboard-question.allow", 10);
    let allowed = wait_until(10, || clipboard_text() == "ck-clip-allow");
    d.check(
        "C",
        "a click on Allow after the grace time allows it once: the window writes CLIPBOARD",
        allowed,
        clipboard_text(),
    );
    d.check("C", "the question is closed", d.by_id("console.clipboard-question").is_none(), "");
    wait_until(10, || d.editor_focused(Some(pwsh)));
    d.type_text(&pwsh_write("ck-clip-second"));
    d.keys("Return");
    let second = wait_until(15, || clipboard_text() == "ck-clip-second");
    d.check(
        "C",
        "the next write of the kernel session goes without asking",
        second && d.by_id("console.clipboard-question").is_none(),
        clipboard_text(),
    );
    d.shot("c-3-allowed");
    drop(sentinel);
}

fn resize(d: &mut Driver, bash: &str) {
    d.keys("alt+Left");
    wait_until(10, || d.editor_focused(Some(bash)));
    let before = d.pane(bash).map_or(0, |p| p.rect.width);
    for _ in 0..3 {
        d.keys("alt+shift+Right");
    }
    let wider = wait_until(10, || d.pane(bash).is_some_and(|p| p.rect.width > before + 30));
    d.check(
        "R",
        "Alt+Shift+Right widens the focused pane",
        wider,
        format!("{before} -> {}", d.pane(bash).map_or(0, |p| p.rect.width)),
    );
    d.shot("w-2-resized");
}

fn notices(d: &Driver, pane: &str) -> Vec<String> {
    d.matching(Some(pane), |id| id.starts_with("console.cell.") && id.ends_with(".notice"))
        .into_iter()
        .map(|node| node.name)
        .collect()
}

fn restart(d: &mut Driver, bash: &str, repo: &str) {
    wait_until(10, || d.editor_focused(Some(bash)));
    d.type_text("exit");
    d.keys("Return");
    let ended = wait_for(60, || d.pane(bash).map(|p| p.header).filter(|h| h.contains("ended")));
    d.check(
        "M",
        "exit ends the kernel; the notebook stays",
        ended.is_some(),
        d.pane(bash).map(|p| p.header).unwrap_or_default(),
    );
    d.shot("m-1-ended");
    d.click_id(&format!("console.pane.{bash}.menu"), 10);
    d.check(
        "M",
        "the notebook menu opens",
        wait_until(10, || d.by_id("console.dialog").is_some()),
        "",
    );
    d.click_id("console.dialog.action.restart-kernel", 10);
    let restarted = wait_until(60, || notices(d, bash).iter().any(|n| n == "Kernel restarted"));
    d.check("M", "a \"Kernel restarted\" cell appears", restarted, notices(d, bash).join("; "));
    let live = wait_for(120, || {
        d.pane(bash).map(|p| p.header).filter(|h| h.contains("bash") && !starting(h))
    });
    d.check(
        "M",
        "a new kernel session serves the notebook",
        live.is_some(),
        d.pane(bash).map(|p| p.header).unwrap_or_default(),
    );
    d.shot("m-2-restarted");
    let pwd = d.run_in(Some(bash), "pwd", 60);
    d.check(
        "M",
        "execution numbers start again at 1",
        pwd.as_ref().is_some_and(|h| h.label.starts_with("run 1,")),
        label(&pwd),
    );
    let leaf = std::path::Path::new(repo)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let dir = pwd.as_ref().and_then(|h| {
        wait_for(15, || d.output_of(Some(bash), &h.cell).filter(|o| o.contains(&leaf)))
    });
    d.check(
        "M",
        "the new kernel starts in the last working directory",
        dir.is_some(),
        pwd.as_ref().and_then(|h| d.output_of(Some(bash), &h.cell)).unwrap_or_default(),
    );
    d.check(
        "M",
        "earlier cells and runs remain",
        d.header_of(Some(bash), "echo \"bash-$BASH_VERSION\"").is_some(),
        "",
    );
    d.shot("m-3-after");
}

fn clipboard_live(d: &mut Driver, bash: &str) {
    let sentinel = SelectionOwner::new("CLIPBOARD", "ck-sentinel");
    let command = format!("{}; read -r line", bash_write("ck-clip-live"));
    if d.by_id("console.dialog").is_some() {
        d.keys("Escape");
        wait_until(5, || d.by_id("console.dialog").is_none());
    }
    if !d.editor_focused(Some(bash)) {
        d.focus_editor(bash);
    }
    d.check(
        "C2",
        "the bash editor has the keyboard",
        wait_until(10, || d.editor_focused(Some(bash))),
        d.focused_id(),
    );
    d.type_text(&command);
    d.keys("Return");
    let asked = wait_until(30, || question_part(d, "text").contains("ck-clip-live"));
    d.check(
        "C2",
        "the restarted kernel session asks again",
        asked,
        format!("{} | {}", question_part(d, "headline"), question_part(d, "text")),
    );
    d.check(
        "C2",
        "the running program keeps the keyboard",
        !d.editor_focused(Some(bash)) && !question_focused(d),
        d.focused_id(),
    );
    d.keys("ctrl+shift+F6");
    d.check(
        "C2",
        "Ctrl+Shift+F6 from the running program reaches the question",
        wait_until(5, || question_focused(d)),
        d.focused_id(),
    );
    d.check(
        "C2",
        "and answers nothing",
        d.by_id("console.clipboard-question").is_some() && clipboard_text() == "ck-sentinel",
        clipboard_text(),
    );
    pause(CLIPBOARD_GRACE_MS + 500);
    d.keys("alt+a");
    d.check(
        "C2",
        "Alt+A then allows: the window writes CLIPBOARD",
        wait_until(10, || clipboard_text() == "ck-clip-live"),
        clipboard_text(),
    );
    d.shot("c2-allowed");
    d.keys("Return");
    d.check(
        "C2",
        "the program gets its line and ends; the editor has the keyboard again",
        wait_until(20, || d.editor_focused(Some(bash))),
        d.focused_id(),
    );
    drop(sentinel);
}

fn close_view(d: &mut Driver, pwsh: &str, main: &str, workspace: &str) {
    d.click_id(&format!("console.sidebar.workspace.{workspace}.new-view"), 10);
    wait_until(10, || d.by_id("console.dialog.name").is_some());
    d.keys("Return");
    let other = wait_for(15, || d.view_named("View 2"));
    d.check("L", "a second view is created", other.is_some(), "");
    let Some(other) = other else { return };
    wait_until(10, || d.by_id("console.content.empty").is_some());
    d.click_id(&format!("console.sidebar.view.{main}"), 10);
    wait_until(15, || d.panes().len() == 2);
    d.click_id(&format!("console.pane.{pwsh}.menu"), 10);
    d.click_id("console.dialog.action.show-in-view", 10);
    d.click_id(&format!("console.dialog.view.{other}"), 10);
    pause(1000);
    d.click_id(&format!("console.sidebar.view.{main}.close"), 10);
    let dialog = wait_for(10, || d.by_id("console.dialog"));
    let row = d.matching(None, |id| {
        id.strip_prefix("console.dialog.kernel.").is_some_and(|rest| !rest.contains('.'))
    });
    let row_text = row.first().map(|r| r.name.clone()).unwrap_or_default();
    let buttons = d.matching(None, |id| {
        id.starts_with("console.dialog.kernel.") && (id.ends_with(".keep") || id.ends_with(".end"))
    });
    let unaffected = d.name_of("console.dialog.unaffected");
    d.check(
        "L",
        "the dialog lists the exclusive kernel with Keep running and End",
        dialog.is_some() && row_text.contains("Bash") && buttons.len() == 2,
        &row_text,
    );
    d.check(
        "L",
        "the shared kernel is listed as unaffected",
        unaffected.contains("PowerShell"),
        &unaffected,
    );
    d.shot("l-1-dialog");
    d.click_id("console.dialog.confirm", 10);
    let detached = wait_for(20, || Some(d.kernels_text()).filter(|k| k.contains("1 detached")));
    d.check(
        "L",
        "Keep running leaves the exclusive kernel detached",
        detached.is_some(),
        d.kernels_text(),
    );
    let shown = wait_until(15, || {
        let panes = d.panes();
        panes.len() == 1 && panes[0].header.contains("pwsh")
    });
    d.check("L", "the window shows the other view", shown, d.pane_headers());
    d.shot("l-2-closed");
}

fn persistence(d: &mut Driver, bash: &str, pwsh: &str, main: &str, workspace: &str) {
    d.click_id(&format!("console.sidebar.closed.{workspace}"), 10);
    d.click_id(&format!("console.sidebar.closed-view.{main}.reopen"), 10);
    let reopened = wait_until(20, || d.panes().len() == 2);
    d.check("P", "the closed view is reopened with its panes", reopened, d.pane_headers());
    d.keys("alt+Right");
    wait_until(10, || d.editor_focused(Some(pwsh)));
    let layout = d.panes();
    pause(2000);
    d.shot("p-1-before-close");
    let closed = d.close();
    d.check("P", "the window closes by itself", closed, "");
    pause(3000);
    if !d.start() {
        d.check("P", "the window opens again", false, "");
        return;
    }
    let again = wait_for(60, || Some(d.panes()).filter(|p| p.len() == 2));
    let same = again.as_ref().is_some_and(|again| {
        layout.len() == 2 && again[0].id == layout[0].id && again[1].id == layout[1].id
    });
    d.check("P", "the same view and panes come back", same, d.pane_ids().join(" "));
    let widths = again.as_ref().is_some_and(|again| {
        layout.first().is_some_and(|before| (again[0].rect.width - before.rect.width).abs() <= 12)
    });
    d.check(
        "P",
        "with the same widths",
        widths,
        format!(
            "{:?} -> {:?}",
            layout.first().map(|p| p.rect.width),
            again.as_ref().map(|a| a[0].rect.width)
        ),
    );
    d.check(
        "P",
        "and the same focused pane",
        wait_until(20, || d.editor_focused(Some(pwsh))),
        d.focused_id(),
    );
    let alive = wait_for(30, || {
        d.pane(bash)
            .map(|p| p.header)
            .filter(|h| h.contains("bash") && !h.contains("ended") && !h.contains("lost"))
    });
    d.check(
        "P",
        "the kernels kept running while no window was open",
        alive.is_some(),
        d.pane(bash).map(|p| p.header).unwrap_or_default(),
    );
    d.shot("p-2-restored");
}

// ---- K: the keyboard alone --------------------------------------------------------------------

fn palette_open(d: &Driver) -> bool {
    d.by_id("console.palette").is_some()
}

fn palette_item_name(d: &Driver, name: &str) -> String {
    d.name_of(&format!("console.palette.item.{name}"))
}

fn open_palette(d: &Driver) -> bool {
    d.keys("ctrl+shift+p");
    wait_until(10, || palette_open(d))
}

/// Ctrl+Shift+P, `query`, Enter: the palette closes and the command runs.
fn palette_command(d: &Driver, query: &str) -> bool {
    if !open_palette(d) {
        d.log(format!("the palette did not open for '{query}'"));
        return false;
    }
    d.type_text(query);
    pause(300);
    d.keys("Return");
    wait_until(10, || !palette_open(d))
}

fn name_in_dialog(d: &Driver, name: &str) {
    wait_until(10, || d.by_id("console.dialog.name").is_some());
    d.keys("ctrl+a");
    d.type_text(name);
    d.keys("Return");
    wait_until(10, || d.by_id("console.dialog").is_none());
}

fn workspace_named(d: &Driver, name: &str) -> bool {
    d.matching(None, |id| {
        id.strip_prefix("console.sidebar.workspace.").is_some_and(|rest| !rest.contains('.'))
    })
    .iter()
    .any(|node| node.name == name)
}

fn palette_field_focused(d: &Driver) -> bool {
    let Some(tree) = d.tree() else { return false };
    let Some(palette) = tree.by_id("console.palette") else { return false };
    tree.within(palette, "console.input-editor").is_some_and(|field| field.focused())
}

fn palette_items(d: &Driver) -> Vec<String> {
    let Some(tree) = d.tree() else { return Vec::new() };
    let Some(list) = tree.by_id("console.palette.list") else { return Vec::new() };
    tree.matching_within(list, |id| id.starts_with("console.palette.item."))
        .into_iter()
        .map(|n| n.name.clone())
        .collect()
}

fn keyboard_walk(d: &mut Driver) {
    let walk = "K";
    // The palette over the PowerShell editor (P left the focus there).
    d.check(walk, "Ctrl+Shift+P opens the command palette", open_palette(d), "");
    let palette_name = d.name_of("console.palette");
    d.check(
        walk,
        "the palette is a dialog named Command palette, its field has the keyboard",
        palette_name == "Command palette" && palette_field_focused(d),
        &palette_name,
    );
    let split = palette_item_name(d, "workbench::SplitRight");
    d.check(
        walk,
        "commands are listed with their keys",
        split == "Split right, Alt+Shift+D",
        &split,
    );
    let listed = palette_items(d).len();
    let window_height =
        d.by_id("console.status-bar").and_then(|bar| d.rect(&bar)).map_or(0, |r| r.bottom());
    let palette_bottom =
        d.by_id("console.palette").and_then(|p| d.rect(&p)).map_or(0, |r| r.bottom());
    d.check(
        walk,
        "the palette shows the rows that fit the window",
        listed >= 3 && palette_bottom <= window_height.max(palette_bottom),
        format!(
            "{listed} rows, palette bottom {palette_bottom}, status bar bottom {window_height}"
        ),
    );
    d.shot("k-1-palette");
    d.type_text("clipboard");
    pause(500);
    let answer = palette_item_name(d, "workbench::AnswerClipboardQuestion");
    d.check(
        walk,
        "the clipboard question command shows Ctrl+Shift+F6",
        answer.contains("Ctrl+Shift+F6"),
        &answer,
    );
    d.keys("ctrl+a");
    d.type_text("split");
    pause(500);
    let first = palette_items(d).into_iter().next().unwrap_or_default();
    d.check(walk, "typing narrows the list", first.starts_with("Split"), &first);
    d.shot("k-2-filtered");
    d.keys("Escape");
    d.check(
        walk,
        "Escape closes the palette and gives the focus back",
        wait_until(10, || !palette_open(d) && d.focused_id() == "console.input-editor"),
        d.focused_id(),
    );

    let made = palette_command(d, "new workspace");
    let title = d.name_of("console.dialog.title");
    d.check(walk, "New workspace asks for a name", made && title == "New workspace", &title);
    name_in_dialog(d, "Keys");
    d.check(
        walk,
        "the workspace is created with an empty view, shown",
        wait_until(20, || workspace_named(d, "Keys") && d.by_id("console.content.empty").is_some()),
        "",
    );
    let made = palette_command(d, "new view");
    let title = d.name_of("console.dialog.title");
    d.check(walk, "New view asks for a name", made && title == "New view", &title);
    name_in_dialog(d, "Walk");
    let view = wait_for(20, || d.view_named("Walk"));
    d.check(
        walk,
        "the view is created and shown",
        view.is_some() && d.by_id("console.content.empty").is_some(),
        "",
    );

    d.keys("ctrl+shift+n");
    wait_until(10, || d.by_id("console.dialog").is_some());
    d.check(walk, "Ctrl+Shift+N, the arrows and Enter choose Bash", d.choose_profile("Bash"), "");
    let k_bash = wait_for(120, || {
        let panes = d.panes();
        (panes.len() == 1 && panes[0].header.contains("bash") && !starting(&panes[0].header))
            .then(|| panes[0].id.clone())
    });
    d.check(walk, "a bash notebook fills the view", k_bash.is_some(), d.pane_headers());
    let Some(k_bash) = k_bash else { return };
    wait_until(15, || d.editor_focused(Some(&k_bash)));
    d.keys("ctrl+shift+n");
    wait_until(10, || d.by_id("console.dialog").is_some());
    d.check(walk, "and PowerShell beside it", d.choose_profile("PowerShell"), "");
    let k_pwsh = wait_for(180, || {
        let panes = d.panes();
        (panes.len() == 2 && panes[1].header.contains("pwsh") && !starting(&panes[1].header))
            .then(|| panes[1].id.clone())
    });
    d.check(walk, "a PowerShell notebook opens to the right", k_pwsh.is_some(), d.pane_headers());
    let Some(k_pwsh) = k_pwsh else { return };
    wait_until(15, || d.editor_focused(Some(&k_pwsh)));
    d.keys("alt+shift+s");
    let three = wait_for(180, || Some(d.panes()).filter(|p| p.len() == 3));
    let below = three
        .as_ref()
        .and_then(|panes| panes.iter().find(|p| p.id != k_bash && p.id != k_pwsh).cloned());
    let top = d.pane(&k_pwsh);
    let split_down = match (&below, &top) {
        (Some(below), Some(top)) => {
            below.rect.y >= top.rect.bottom() - 2 && (below.rect.x - top.rect.x).abs() <= 2
        }
        _ => false,
    };
    d.check(
        walk,
        "Alt+Shift+S splits PowerShell downwards",
        split_down,
        d.panes()
            .iter()
            .map(|p| format!("{} {}", p.header, p.rect))
            .collect::<Vec<_>>()
            .join(" | "),
    );
    let Some(k_down) = below.map(|p| p.id) else { return };
    wait_until(180, || d.pane(&k_down).is_some_and(|p| !starting(&p.header)));
    d.shot("k-3-three-panes");

    d.check(
        walk,
        "the new pane below has the focus",
        wait_until(15, || d.editor_focused(Some(&k_down))),
        d.focused_id(),
    );
    d.keys("alt+Up");
    d.check(
        walk,
        "Alt+Up moves the focus to the pane above",
        wait_until(10, || d.editor_focused(Some(&k_pwsh))),
        d.focused_id(),
    );
    d.keys("alt+Left");
    d.check(
        walk,
        "Alt+Left moves it to bash",
        wait_until(10, || d.editor_focused(Some(&k_bash))),
        d.focused_id(),
    );
    d.keys("shift+F6");
    let sidebar =
        wait_for(10, || Some(d.focused_id()).filter(|id| id.starts_with("console.sidebar")));
    d.check(
        walk,
        "Shift+F6 from the first pane reaches the sidebar",
        sidebar.is_some(),
        d.focused_id(),
    );
    d.keys("F6");
    d.check(
        walk,
        "F6 goes back to the first pane",
        wait_until(10, || d.editor_focused(Some(&k_bash))),
        d.focused_id(),
    );

    let narrow = d.pane(&k_bash).map_or(0, |p| p.rect.width);
    for _ in 0..3 {
        d.keys("alt+shift+Right");
    }
    let widened = wait_until(10, || d.pane(&k_bash).is_some_and(|p| p.rect.width > narrow + 30));
    d.check(
        walk,
        "Alt+Shift+Right widens the bash pane",
        widened,
        format!("{narrow} -> {}", d.pane(&k_bash).map_or(0, |p| p.rect.width)),
    );
    let ran = d.run_in(Some(&k_bash), "echo k-walk-ran", 60);
    let out = ran.as_ref().and_then(|h| {
        wait_for(15, || d.output_of(Some(&k_bash), &h.cell).filter(|o| o.contains("k-walk-ran")))
    });
    d.check(walk, "a command runs", out.is_some(), label(&ran));

    // The line read, with an Escape written as ESC: the Escape sent to the program is in it.
    let live = r#"read -r k; echo "k-got-${k//$'\e'/ESC}""#;
    wait_until(10, || d.editor_focused(Some(&k_bash)));
    d.type_text(live);
    d.keys("Return");
    let running = wait_for(30, || d.header_of(Some(&k_bash), live).filter(|h| h.is("running")));
    let took = running.is_some() && wait_until(10, || !d.editor_focused(Some(&k_bash)));
    d.check(walk, "a running program takes the keyboard", took, label(&running));
    d.keys("Escape");
    d.check(
        walk,
        "Escape gives the keyboard to the editor",
        wait_until(5, || d.editor_focused(Some(&k_bash))),
        d.focused_id(),
    );
    d.keys("ctrl+shift+Up");
    d.check(
        walk,
        "Ctrl+Shift+Up gives it back to the program",
        wait_until(5, || !d.editor_focused(Some(&k_bash))),
        d.focused_id(),
    );
    let over = open_palette(d);
    d.type_text("send");
    pause(500);
    let escape_item = d.by_id("console.palette.item.notebook::SendEscape");
    let next_item = d.by_id("console.palette.item.notebook::SendNextKey");
    d.check(
        walk,
        "the palette opens over the running program, with its commands",
        over && escape_item.is_some() && next_item.is_some(),
        format!(
            "{} | {}",
            palette_item_name(d, "notebook::SendEscape"),
            palette_item_name(d, "notebook::SendNextKey")
        ),
    );
    d.shot("k-4-palette-over-program");
    d.keys("ctrl+a");
    d.type_text("send the next key");
    pause(300);
    d.keys("Return");
    wait_until(10, || !palette_open(d));
    d.keys("Escape");
    pause(1200);
    d.check(
        walk,
        "after Send the next key, Escape is the program's: the live cell keeps the keyboard",
        !d.editor_focused(Some(&k_bash)),
        d.focused_id(),
    );
    d.type_text("answer");
    d.keys("Return");
    let finished = wait_for(30, || d.header_of(Some(&k_bash), live).filter(|h| !h.busy()));
    let answer = finished.as_ref().and_then(|h| {
        wait_for(15, || {
            d.output_of(Some(&k_bash), &h.cell).filter(|o| o.contains("k-got-ESCanswer"))
        })
    });
    d.check(
        walk,
        "the program read its line and ended; the editor has the keyboard again",
        answer.is_some() && wait_until(10, || d.editor_focused(Some(&k_bash))),
        finished.as_ref().and_then(|h| d.output_of(Some(&k_bash), &h.cell)).unwrap_or_default(),
    );
    d.shot("k-5-program-done");

    let closing = palette_command(d, "close view");
    wait_until(10, || d.by_id("console.dialog").is_some());
    let rows = d.matching(None, |id| {
        id.strip_prefix("console.dialog.kernel.").is_some_and(|rest| !rest.contains('.'))
    });
    let title = d.name_of("console.dialog.title");
    d.check(
        walk,
        "Close view asks, listing the three kernels",
        closing && title == "Close view \u{201c}Walk\u{201d}?" && rows.len() == 3,
        format!("{title} | {} rows", rows.len()),
    );
    d.shot("k-6-close-view");
    d.keys("Return");
    let detached = wait_for(20, || Some(d.kernels_text()).filter(|k| k.contains("3 detached")));
    d.check(
        walk,
        "Enter keeps them running, detached, and the view closes",
        detached.is_some() && d.by_id("console.dialog").is_none() && d.view_named("Walk").is_none(),
        d.kernels_text(),
    );
    d.shot("k-7-closed");

    // A keymap file (spec §10.6): its bad entry is one notice; its keys apply.
    let config = Channel::new(d.setup.channel.clone())
        .ok()
        .and_then(|channel| Dirs::for_channel(&channel).ok())
        .map(|dirs| dirs.config);
    let Some(config) = config else {
        d.check(walk, "the channel's configuration directory", false, "");
        return;
    };
    let _ = std::fs::create_dir_all(&config);
    let keymap = config.join("keymap.toml");
    let written = std::fs::write(
        &keymap,
        "[bindings]\n\"palette::Toggle\" = [\"ctrl-shift-p\", \"f1\"]\n\"workbench::CloseView\" = \"ctrl-alt-w\"\n\"workbench::NoSuchCommand\" = \"f9\"\n",
    );
    d.check(walk, "the keymap file is written", written.is_ok(), keymap.display().to_string());
    let closed = d.close();
    d.check(walk, "the window closes by itself", closed, "");
    pause(3000);
    if !d.start() {
        d.check(walk, "the window opens again with a keymap file", false, "");
        return;
    }
    let notice =
        wait_for(30, || Some(d.name_of("console.toast")).filter(|t| t.contains("NoSuchCommand")));
    d.check(
        walk,
        "a keymap file with a bad entry is one notice; the window opens",
        notice.is_some(),
        notice.unwrap_or_default(),
    );
    d.shot("k-8-keymap-notice");
    pause(2000);
    d.keys("F1");
    d.check(walk, "the file's key F1 opens the palette", wait_until(10, || palette_open(d)), "");
    d.type_text("close view");
    pause(500);
    let close_item = palette_item_name(d, "workbench::CloseView");
    d.check(
        walk,
        "the palette shows the file's key for Close view",
        close_item == "Close view, Ctrl+Alt+W",
        &close_item,
    );
    d.shot("k-9-keymap-keys");
    d.keys("Escape");
    let _ = std::fs::remove_file(&keymap);
}

// ---- W: the realistic workflow ---------------------------------------------------------------

const SERVER: &str = r#"import http.server, os, time
START = repr(time.time())
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        body = ("pid=%d start=%s" % (os.getpid(), START)).encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *args):
        pass
print("api server pid", os.getpid(), flush=True)
http.server.ThreadingHTTPServer(("127.0.0.1", 8765), H).serve_forever()
"#;

const LOOP: &str = r#"import os, sys, time, datetime, urllib.request
count = int(sys.argv[1]) if len(sys.argv) > 1 else 200
log = os.path.join(os.path.dirname(os.path.abspath(__file__)), "tick.log")
for i in range(1, count + 1):
    t = datetime.datetime.now(datetime.timezone.utc).strftime("%H:%M:%S.%f")[:-3]
    try:
        with urllib.request.urlopen("http://127.0.0.1:8765/", timeout=5) as r:
            line = "tick %d %d %s loop-pid=%d t=%s" % (i, r.status, r.read().decode().strip(), os.getpid(), t)
    except Exception as e:
        line = "tick %d FAILED loop-pid=%d t=%s %s" % (i, os.getpid(), t, e)
    print(line, flush=True)
    with open(log, "a") as f:
        f.write(line + "\n")
    time.sleep(2)
"#;

fn api() -> String {
    use std::io::{Read as _, Write as _};
    let Ok(mut stream) = std::net::TcpStream::connect_timeout(
        &([127, 0, 0, 1], 8765).into(),
        Duration::from_secs(5),
    ) else {
        return "unreachable".to_owned();
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.write_all(b"GET / HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n");
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    response
        .split("\r\n\r\n")
        .nth(1)
        .map_or_else(|| format!("bad answer: {response:?}"), |body| body.trim().to_owned())
}

fn tick_lines(repo: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(repo.join("tick.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// What the restarts must not change.
struct Before {
    survivors: BTreeMap<String, procs::Proc>,
    api: String,
    ticks: usize,
    panes: Vec<String>,
    shell_pid: String,
}

fn survivors() -> BTreeMap<String, procs::Proc> {
    procs::named(&["console-host", "python3", "nvim"])
}

/// Saves nvim's buffer to another file from insert mode (Ctrl+O runs one command): the buffer
/// stays unsaved, and the file shows what it holds.
fn save_copy(d: &Driver, notes: &str, name: &str) -> String {
    d.focus_live(notes);
    d.keys("ctrl+o");
    d.type_text(&format!(":silent w! {name}"));
    d.keys("Return");
    let file = d.setup.repo.join(name);
    wait_until(15, || file.exists());
    std::fs::read_to_string(&file).unwrap_or_default()
}

fn verify(d: &mut Driver, stage: &str, before: &Before, shell: &str, notes: &str) {
    let now = survivors();
    let gone = procs::missing(&before.survivors, &now);
    d.check(
        "W",
        &format!("{stage}: every console-host, the API server and nvim are the same processes"),
        gone.is_empty(),
        format!(
            "before: {}; gone: {}",
            before.survivors.keys().cloned().collect::<Vec<_>>().join(" "),
            gone.join(" ")
        ),
    );
    let api_now = api();
    d.check(
        "W",
        &format!("{stage}: the API server still answers, as the same process"),
        api_now == before.api,
        format!("{api_now} (before: {})", before.api),
    );
    let ticks = tick_lines(&d.setup.repo).len();
    d.check(
        "W",
        &format!("{stage}: the test loop kept going"),
        ticks > before.ticks,
        format!("{} -> {ticks} tick lines", before.ticks),
    );
    let mut ids = d.pane_ids();
    ids.sort();
    let mut was = before.panes.clone();
    was.sort();
    let broken = d
        .panes()
        .iter()
        .filter(|p| {
            p.header.contains("ended") || p.header.contains("lost") || p.header.contains("failed")
        })
        .count();
    d.check(
        "W",
        &format!("{stage}: the same four notebooks, none lost"),
        ids.len() == 4 && ids == was && broken == 0,
        d.pane_headers(),
    );
    d.focus_editor(shell);
    let kept = d.say(Some(shell), "echo \"$wstate\"", "kept-across-restarts");
    d.check(
        "W",
        &format!("{stage}: the plain shell keeps its variable"),
        kept.is_some(),
        kept.unwrap_or_default(),
    );
    let pid = d.say(Some(shell), "echo \"w-shell-pid=$$\"", "w-shell-pid=");
    let pid = pid.map(|line| line.trim().to_owned()).unwrap_or_default();
    d.check(
        "W",
        &format!("{stage}: and is the same kernel process"),
        pid == before.shell_pid,
        format!("{pid} (before: {})", before.shell_pid),
    );
    let text = save_copy(d, notes, &format!("unsaved-{stage}.txt"));
    d.check(
        "W",
        &format!("{stage}: the notes editor still holds its unsaved text"),
        text.contains("unsaved-notes-w"),
        &text,
    );
    d.check(
        "W",
        &format!("{stage}: and notes.md was never written"),
        !d.setup.repo.join("notes.md").exists(),
        "",
    );
    d.check(
        "W",
        &format!("{stage}: nvim still fills its pane"),
        d.within(Some(notes), "console.pane.full-screen").is_some(),
        "",
    );
}

fn workflow(d: &mut Driver) {
    let repo = d.setup.repo.clone();
    let written = std::fs::write(repo.join("server.py"), SERVER)
        .and_then(|()| std::fs::write(repo.join("loop.py"), LOOP));
    if written.is_err() {
        d.check("W", "the scenario's files are written", false, "");
        return;
    }
    let cd = format!("cd '{}'", repo.display());
    if !d.start() {
        d.check("W", "the window opens", false, "");
        return;
    }
    let Some(api_pane) = first_pane(d, "bash") else {
        d.check("W", "the default view shows one bash notebook", false, d.pane_headers());
        return;
    };
    d.check("W", "the default view shows one bash notebook", true, d.pane_headers());
    d.run_in(Some(&api_pane), &cd, 60);
    d.run_in(Some(&api_pane), "python3 server.py", 15);
    let up = wait_for(60, || Some(api()).filter(|a| a.starts_with("pid=")));
    d.check(
        "W",
        "the API server answers on its port",
        up.is_some(),
        up.clone().unwrap_or_else(api),
    );

    let loop_pane = new_notebook(d, &[api_pane.as_str()], "Bash", "bash");
    d.check(
        "W",
        "a second notebook opens for the test loop",
        loop_pane.is_some(),
        d.pane_headers(),
    );
    let Some(loop_pane) = loop_pane else { return };
    d.focus_editor(&loop_pane);
    d.run_in(Some(&loop_pane), &cd, 60);
    d.run_in(Some(&loop_pane), W_LOOP, 10);
    let started = wait_until(60, || tick_lines(&repo).len() >= 3);
    d.check(
        "W",
        "the test loop calls the server every two seconds",
        started,
        tick_lines(&repo).iter().take(2).cloned().collect::<Vec<_>>().join(" | "),
    );

    d.focus_editor(&loop_pane);
    d.keys("alt+shift+s");
    let shell =
        d.wait_new_pane(&[api_pane.as_str(), loop_pane.as_str()], "bash", 180).map(|p| p.id);
    d.check("W", "a third notebook opens for the plain shell", shell.is_some(), d.pane_headers());
    let Some(shell) = shell else { return };
    d.focus_editor(&shell);
    d.run_in(Some(&shell), &cd, 60);
    d.run_in(Some(&shell), "wstate=kept-across-restarts", 60);
    let shell_pid =
        d.say(Some(&shell), "echo \"w-shell-pid=$$\"", "w-shell-pid=").map(|l| l.trim().to_owned());
    d.check(
        "W",
        "the shell reports its process ID",
        shell_pid.is_some(),
        shell_pid.clone().unwrap_or_default(),
    );

    d.focus_live(&api_pane);
    d.keys("alt+shift+s");
    let notes = d
        .wait_new_pane(&[api_pane.as_str(), loop_pane.as_str(), shell.as_str()], "bash", 180)
        .map(|p| p.id);
    d.check("W", "a fourth notebook opens for the notes", notes.is_some(), d.pane_headers());
    let Some(notes) = notes else {
        d.shot("w-w0-failed");
        return;
    };
    d.focus_editor(&notes);
    d.run_in(Some(&notes), &cd, 60);
    d.type_text("nvim notes.md");
    d.keys("Return");
    let full = wait_until(30, || d.within(Some(&notes), "console.pane.full-screen").is_some());
    d.check("W", "nvim fills the notes pane", full, "");
    pause(1500);
    d.type_text("iunsaved-notes-w");
    pause(1000);
    let text = save_copy(d, &notes, "unsaved-before.txt");
    d.check(
        "W",
        "nvim holds typed text that is not saved (checked by writing a copy)",
        text.contains("unsaved-notes-w") && !repo.join("notes.md").exists(),
        &text,
    );

    let before = Before {
        survivors: survivors(),
        api: api(),
        ticks: tick_lines(&repo).len(),
        panes: d.pane_ids(),
        shell_pid: shell_pid.unwrap_or_default(),
    };
    let consoled = d.setup.exe.with_file_name("consoled");
    let daemons = procs::daemons(&consoled, &d.setup.channel);
    let count = |prefix: &str| before.survivors.keys().filter(|k| k.starts_with(prefix)).count();
    d.check(
        "W",
        "four session hosts, a Python server and loop, and nvim are running",
        count("console-host/") >= 4 && count("python3/") >= 2 && count("nvim/") >= 1,
        before.survivors.keys().cloned().collect::<Vec<_>>().join(" "),
    );
    d.check("W", "one daemon serves them", daemons.len() == 1, format!("{daemons:?}"));
    d.focus_live(&notes);
    pause(2000);
    d.shot("w-w1-before-gui-restart");

    let closed = d.close();
    d.check("W", "the window closes by itself", closed, "");
    pause(8000);
    let while_closed = tick_lines(&repo).len();
    d.check(
        "W",
        "while no window is open, the loop and the server go on",
        while_closed > before.ticks && api() == before.api,
        format!("{} -> {while_closed}", before.ticks),
    );
    if !d.start() {
        d.check("W", "the window opens again", false, "");
        return;
    }
    let four = wait_until(60, || {
        let panes = d.panes();
        panes.len() == 4
            && panes
                .iter()
                .all(|p| !p.header.contains("starting") && !p.header.contains("reconnect"))
    });
    d.check("W", "the window shows the same layout", four, d.pane_headers());
    pause(3000);
    d.shot("w-w2-after-gui-restart");
    verify(d, "gui", &before, &shell, &notes);
    d.shot("w-w3-gui-checked");

    let old = procs::daemons(&consoled, &d.setup.channel);
    let before_kill = Before {
        survivors: survivors(),
        api: api(),
        ticks: tick_lines(&repo).len(),
        panes: d.pane_ids(),
        shell_pid: before.shell_pid.clone(),
    };
    d.check("W", "the daemon to kill is the one of this run", old.len() == 1, format!("{old:?}"));
    let Some(&old_pid) = old.first() else { return };
    procs::kill(old_pid);
    let killed = Instant::now();
    let new = wait_for(90, || {
        procs::daemons(&consoled, &d.setup.channel).into_iter().find(|p| *p != old_pid)
    });
    d.check(
        "W",
        "the window starts a new daemon by itself",
        new.is_some(),
        format!("old {old_pid}, new {new:?}"),
    );
    let back = wait_until(120, || {
        let panes = d.panes();
        panes.len() == 4
            && panes.iter().all(|p| !starting(&p.header) && !p.header.contains("reconnect"))
    });
    d.check(
        "W",
        "the window shows the four notebooks again",
        back,
        format!("{}; {} s after the kill", d.pane_headers(), killed.elapsed().as_secs()),
    );
    pause(3000);
    d.shot("w-w5-after-daemon-restart");
    verify(d, "daemon", &before_kill, &shell, &notes);
    d.shot("w-w6-daemon-checked");

    let done = wait_for(600, || d.header_of(Some(&loop_pane), W_LOOP).filter(|h| !h.busy()));
    d.check("W", "the test loop finishes all its ticks", done.is_some(), label(&done));
    let lines = tick_lines(&repo);
    let numbers: Vec<usize> = lines
        .iter()
        .filter_map(|l| l.strip_prefix("tick ")?.split(' ').next()?.parse().ok())
        .collect();
    d.check(
        "W",
        &format!("the loop's file holds ticks 1 to {W_TICKS}, each once, in order"),
        numbers == (1..=W_TICKS).collect::<Vec<_>>(),
        format!("{} lines", numbers.len()),
    );
    let bad: Vec<&String> = lines
        .iter()
        .filter(|l| !(l.contains(" 200 pid=") && l.contains(" loop-pid=") && l.contains(" t=")))
        .collect();
    d.check(
        "W",
        "every tick was answered 200",
        bad.is_empty(),
        format!("{:?}", bad.iter().take(2).collect::<Vec<_>>()),
    );
    let field = |line: &str, name: &str| {
        line.split(' ').find_map(|part| part.strip_prefix(name)).map(str::to_owned)
    };
    let servers: std::collections::BTreeSet<String> = lines
        .iter()
        .filter_map(|l| Some(format!("{}/{}", field(l, "pid=")?, field(l, "start=")?)))
        .collect();
    d.check(
        "W",
        "every tick came from the same server process",
        servers.len() == 1,
        format!("{servers:?}"),
    );
    let loops: std::collections::BTreeSet<String> =
        lines.iter().filter_map(|l| field(l, "loop-pid=")).collect();
    d.check(
        "W",
        "every tick ran in the same test-loop process",
        loops.len() == 1,
        format!("{loops:?}"),
    );
    let stamps: Vec<f64> = lines
        .iter()
        .filter_map(|l| {
            let t = field(l, "t=")?;
            let mut parts = t.split(':');
            let (h, m, s) = (
                parts.next()?.parse::<f64>().ok()?,
                parts.next()?.parse::<f64>().ok()?,
                parts.next()?.parse::<f64>().ok()?,
            );
            Some(h * 3600.0 + m * 60.0 + s)
        })
        .collect();
    let gap = stamps.windows(2).map(|w| w[1] - w[0]).fold(0.0_f64, f64::max);
    d.check(
        "W",
        "no gap between ticks above 6 seconds (two restarts inside)",
        gap < 6.0,
        format!("largest gap {gap:.2} s"),
    );
    d.shot("w-w7-loop-done");

    d.focus_live(&notes);
    d.keys("ctrl+o");
    d.type_text(":q!");
    d.keys("Return");
    let nvim_ended =
        wait_for(30, || d.header_of(Some(&notes), "nvim notes.md").filter(|h| !h.busy()));
    d.check(
        "W",
        "nvim ends when told to; the notes are not written",
        nvim_ended.is_some() && !repo.join("notes.md").exists(),
        label(&nvim_ended),
    );
    d.focus_live(&api_pane);
    d.keys("ctrl+c");
    let server_ended =
        wait_for(30, || d.header_of(Some(&api_pane), "python3 server.py").filter(|h| !h.busy()));
    d.check("W", "Ctrl+C ends the server", server_ended.is_some(), label(&server_ended));
    d.shot("w-w8-end");
}

// ---- H: the huge output -----------------------------------------------------------------------

/// Switches the session's assistive technology on or off (`org.a11y.Status.IsEnabled`), as
/// starting or quitting Orca does: AccessKit builds and serves the window's tree only while on.
fn set_a11y(enabled: bool) {
    let value = format!("variant:boolean:{enabled}");
    super::desktop::run(
        "dbus-send",
        &[
            "--session",
            "--print-reply",
            "--dest=org.a11y.Bus",
            "/org/a11y/bus",
            "org.freedesktop.DBus.Properties.Set",
            "string:org.a11y.Status",
            "string:IsEnabled",
            &value,
        ],
    );
}

const FLOOD: &str = r#"import sys
total = int(sys.argv[1]) * 1000 * 1000
lines = total // 80
needle_at = lines - 100
filler = "x" * 61
out = sys.stdout.buffer
n = 0
block = 4000
while n < lines:
    end = min(n + block, lines)
    parts = []
    for i in range(n, end):
        if i == needle_at:
            parts.append("needle-near-the-end %011d %s\n" % (i, "y" * 41))
        else:
            parts.append("flood %011d %s\n" % (i, filler))
    out.write("".join(parts).encode("ascii"))
    n = end
out.flush()
print("flood-done", lines)
"#;

fn percentile(values: &[f64], p: f64) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    if sorted.is_empty() {
        return 0.0;
    }
    let index = ((p * sorted.len() as f64).ceil() as usize).saturating_sub(1).min(sorted.len() - 1);
    sorted[index]
}

fn summary(values: &[f64]) -> String {
    if values.is_empty() {
        return "no sample".to_owned();
    }
    let max = values.iter().copied().fold(0.0, f64::max);
    format!(
        "p50 {:.1} ms, p95 {:.1} ms, max {max:.1} ms, n={}",
        percentile(values, 0.5),
        percentile(values, 0.95),
        values.len()
    )
}

/// The screen probe of `tests/workbench.ps1`: a key, then copies of a small box of the screen
/// in a tight loop until the glyph shows; no accessibility call while a sample is taken.
struct Probe {
    x: i16,
    y: i16,
    width: u16,
    height: u16,
    need: usize,
}

/// One key through XTEST.
fn key(name: &str) {
    super::desktop::run("xdotool", &["key", name]);
}

/// H: whether a click on the other notebook's prompt during a flood gives it the keyboard
/// (spec §3.1), by one key and the screen probe. Reported as `KNOWN` either way until package
/// M3-19 makes it a check; "not run" when it could not be tried.
fn click_during_flood(
    d: &mut Driver,
    x: &X11,
    probe: Option<&Probe>,
    prompt: (i32, i32),
    phase: &str,
) {
    let what =
        format!("{phase}: a click on the other notebook during the flood gives it the keyboard");
    let Some(probe) = probe else {
        d.checks.known("H", &what, false, "not run: the screen probe found no glyph");
        return;
    };
    if procs::with_arg("flood.py").is_empty() {
        d.checks.known("H", &what, false, "not run: the flood had ended before the click");
        return;
    }
    d.desktop.click(prompt.0, prompt.1);
    let (shown, _) = probe_samples(x, probe, 1, Duration::from_secs(3));
    let detail = match shown.first() {
        Some(ms) => format!("the key's glyph showed in {ms:.1} ms"),
        None => "the key's glyph did not show within 3 s; the window's root moves the focus back \
                 to the pane its workbench says is focused on every daemon message, before the \
                 frame that tells the workbench of the click (crates/console-ui/src/root.rs \
                 `sync_focus`; GPUI's focus-in listeners run after a draw)"
            .to_owned(),
    };
    d.checks.known("H", &what, !shown.is_empty(), detail);
}

/// Calibrates the probe on the live screen of `pane`: types `m` five times, finds the box of
/// pixels it changes, and how many must change.
fn probe_setup(d: &Driver, x: &X11, pane: &str) -> Option<Probe> {
    let screen = d.live_screens(Some(pane)).into_iter().next()?;
    d.click(&screen);
    let rect = d.rect(&screen)?;
    let (sx, sy) = d.screen_point(rect.x, rect.y);
    let (w, h) = (rect.width.clamp(16, 400) as u16, rect.height.clamp(16, 120) as u16);
    let mut counts = Vec::new();
    let mut found: Option<(usize, usize, usize, usize)> = None;
    for _ in 0..5 {
        let empty = x.grab(sx as i16, sy as i16, w, h).ok()?;
        key("m");
        pause(500);
        let with = x.grab(sx as i16, sy as i16, w, h).ok()?;
        counts.push(differing(&with, &empty));
        if let Some((x0, y0, x1, y1)) = differing_box(&with, &empty, usize::from(w)) {
            found = Some(match found {
                None => (x0, y0, x1, y1),
                Some((a, b, c, e)) => (a.min(x0), b.min(y0), c.max(x1), e.max(y1)),
            });
        }
        key("BackSpace");
        pause(500);
    }
    counts.sort_unstable();
    let glyph = counts[2];
    d.log(format!("probe calibration in ({sx}, {sy}, {w}x{h}): the glyph changes {glyph} pixels (counts {counts:?}), box {found:?}"));
    let (x0, y0, x1, y1) = found?;
    (glyph >= 16).then(|| Probe {
        x: (sx as usize + x0.saturating_sub(4)) as i16,
        y: (sy as usize + y0.saturating_sub(4)) as i16,
        width: (x1 - x0 + 9).max(16) as u16,
        height: (y1 - y0 + 9).max(16) as u16,
        need: (glyph / 2).max(8),
    })
}

/// Up to `count` probe samples: the key, the time to its glyph (at most `wait`), Backspace, a
/// pause; it stops after three glyphs in a row did not show.
fn probe_samples(x: &X11, probe: &Probe, count: usize, wait: Duration) -> (Vec<f64>, usize) {
    let mut ms = Vec::new();
    let mut lost = 0;
    let mut lost_in_a_row = 0;
    for _ in 0..count {
        if lost_in_a_row == 3 {
            break;
        }
        let Ok(empty) = x.grab(probe.x, probe.y, probe.width, probe.height) else { continue };
        let started = Instant::now();
        key("m");
        let mut seen = None;
        while started.elapsed() < wait {
            if let Ok(now) = x.grab(probe.x, probe.y, probe.width, probe.height)
                && differing(&now, &empty) >= probe.need
            {
                seen = Some(started.elapsed().as_secs_f64() * 1000.0);
                break;
            }
        }
        match seen {
            Some(t) => {
                ms.push(t);
                lost_in_a_row = 0;
            }
            None => {
                lost += 1;
                lost_in_a_row += 1;
            }
        }
        pause(120);
        key("BackSpace");
        let settle = Instant::now();
        while settle.elapsed() < Duration::from_secs(1) {
            if x.grab(probe.x, probe.y, probe.width, probe.height)
                .is_ok_and(|now| differing(&now, &empty) < probe.need)
            {
                break;
            }
            pause(5);
        }
        pause(150);
    }
    (ms, lost)
}

/// One key typed into the live cell and the time until its text shows it through AT-SPI, at most
/// `wait` (a coarse figure, compared with itself only).
fn echo_sample(d: &Driver, pane: &str, wait: Duration) -> f64 {
    let started = Instant::now();
    key("a");
    let mut took = wait.as_secs_f64() * 1000.0;
    while started.elapsed() < wait {
        if d.live_text(Some(pane)).is_some_and(|t| t.contains(">>> a")) {
            took = started.elapsed().as_secs_f64() * 1000.0;
            break;
        }
    }
    key("BackSpace");
    let erase = Instant::now();
    while erase.elapsed() < wait {
        if d.live_text(Some(pane)).is_some_and(|t| !t.contains(">>> a")) {
            break;
        }
    }
    took
}

fn flood(d: &mut Driver, flood_mb: u64) {
    let repo = d.setup.repo.clone();
    if std::fs::write(repo.join("flood.py"), FLOOD).is_err() {
        d.check("H", "flood.py is written", false, "");
        return;
    }
    let consoled = d.setup.exe.with_file_name("consoled");
    // The window's frame timer (a build with console-ui's feature `profile`; nothing without
    // it) and GPUI's frame durations: where the window's time goes under the flood (M-06, M-08).
    let frame_log = d.setup.out.join("logs").join("frames.log");
    d.env.push((frames::LOG_VAR.to_owned(), frame_log.display().to_string()));
    d.env.push(("ZED_MEASUREMENTS".to_owned(), "1".to_owned()));
    if !d.start() {
        d.check("H", "the window opens", false, "");
        return;
    }
    let mut parts: Vec<(String, u128, u128, u64, u64)> = Vec::new();
    let stdio_len = |d: &Driver| std::fs::metadata(d.stdio_log()).map_or(0, |m| m.len());
    let Some(flood_pane) = first_pane(d, "bash") else {
        d.check("H", "the default view shows one bash notebook", false, d.pane_headers());
        return;
    };
    d.check("H", "the default view shows one bash notebook", true, d.pane_headers());
    d.run_in(Some(&flood_pane), &format!("cd '{}'", repo.display()), 60);
    let type_pane = new_notebook(d, &[flood_pane.as_str()], "Bash", "bash");
    d.check("H", "a second notebook opens beside it", type_pane.is_some(), d.pane_headers());
    let Some(type_pane) = type_pane else {
        d.shot("h-0-failed");
        return;
    };
    d.focus_editor(&type_pane);
    d.type_text("python3");
    d.keys("Return");
    let prompt =
        wait_until(40, || d.live_text(Some(&type_pane)).is_some_and(|t| t.contains(">>>")));
    d.check("H", "the second notebook runs a Python prompt in a live cell", prompt, "");
    if !prompt {
        d.shot("h-0-failed");
        return;
    }
    let x = match X11::connect() {
        Ok(x) => x,
        Err(error) => {
            d.check("H", "the X server for the screen probe", false, format!("{error:#}"));
            return;
        }
    };
    let probe = probe_setup(d, &x, &type_pane);
    d.check("H", "the screen probe finds the typed glyph on the live screen", probe.is_some(), "");
    let (idle_from, idle_bytes) = (frames::now_ms(), stdio_len(d));
    let idle_probe = probe.as_ref().map(|p| probe_samples(&x, p, 40, Duration::from_secs(2)));
    parts.push(("idle, typing".to_owned(), idle_from, frames::now_ms(), idle_bytes, stdio_len(d)));
    let idle: Vec<f64> =
        (0..20).map(|_| echo_sample(d, &type_pane, Duration::from_secs(3))).collect();
    d.check(
        "H",
        "idle: typed characters in the Python prompt appear",
        percentile(&idle, 0.95) < 3000.0,
        format!(
            "screen probe: {}; AT-SPI polling: {}",
            idle_probe.as_ref().map_or("none".to_owned(), |(ms, _)| summary(ms)),
            summary(&idle)
        ),
    );

    let daemon_pid = procs::daemons(&consoled, &d.setup.channel).first().copied();
    let gui_pid = d.pid();
    let rss = |pid: Option<u32>| pid.map_or(0, procs::resident);
    let cpu = |pid: Option<u32>| pid.map_or(0, procs::cpu_ticks);
    let (base_daemon, base_gui) = (rss(daemon_pid), rss(gui_pid));
    let (mut peak_daemon, mut peak_gui) = (base_daemon, base_gui);
    let command = format!("python3 flood.py {flood_mb}");
    // Where to click, read while AT-SPI is on: the flood's editor and the prompt's screen.
    let flood_editor =
        d.within(Some(&flood_pane), "console.input-editor").and_then(|editor| d.point_of(&editor));
    let prompt_screen =
        d.live_screens(Some(&type_pane)).into_iter().next().and_then(|screen| d.point_of(&screen));
    let (Some(flood_editor), Some(prompt_screen)) = (flood_editor, prompt_screen) else {
        d.check("H", "the flood's editor and the prompt's screen are found", false, "");
        return;
    };
    // Two floods: the first with assistive technology off (`org.a11y.Status.IsEnabled` false:
    // the window builds no accessibility tree), the second with it on, as with Orca running.
    // While a flood runs nothing is asked through AT-SPI: the screen probe types and reads the
    // screen, and the flood's end is its process ending.
    let mut done = None;
    for (phase, a11y) in [("assistive technology off", false), ("AT-SPI on", true)] {
        if !a11y {
            set_a11y(false);
            pause(2000);
            let registered = gui_pid.is_some_and(|pid| d.atspi.application_of(pid).is_some());
            d.log(format!("AT-SPI switched off; the window still on the bus: {registered}"));
        }
        d.desktop.click(flood_editor.0, flood_editor.1);
        d.desktop.type_text(&command);
        let started = Instant::now();
        let (flood_from, flood_bytes) = (frames::now_ms(), stdio_len(d));
        d.desktop.keys("Return");
        pause(1000);
        // A click on the other notebook's prompt while the flood's pane has the keyboard, then
        // one key: first thing, so that the flood (tens of seconds) is sure to be running.
        click_during_flood(d, &x, probe.as_ref(), prompt_screen, phase);
        // The other notebook takes the keyboard by the keyboard (Alt+Right: the pane to the
        // right, spec §3.1), whatever the click did; from the right-hand pane it stays there.
        d.desktop.keys("alt+Right");
        pause(300);
        d.shot(&format!("h-1-{}", if a11y { "at-on" } else { "at-off" }));
        let (cpu_gui, cpu_daemon) = (cpu(gui_pid), cpu(daemon_pid));
        let main_thread = |pid: Option<u32>| pid.map_or(0, |pid| procs::thread_cpu_ticks(pid, pid));
        let cpu_gui_main = main_thread(gui_pid);
        // At most three seconds a glyph: a window that does not answer then is not waited for.
        let busy = probe.as_ref().map(|p| probe_samples(&x, p, 40, Duration::from_secs(3)));
        let probed = started.elapsed().as_secs_f64();
        let ended = wait_until(1200, || {
            peak_daemon = peak_daemon.max(rss(daemon_pid));
            peak_gui = peak_gui.max(rss(gui_pid));
            procs::with_arg("flood.py").is_empty()
        });
        let seconds = started.elapsed().as_secs_f64();
        parts.push((
            format!("{phase}, the flood"),
            flood_from,
            frames::now_ms(),
            flood_bytes,
            stdio_len(d),
        ));
        let ticks = |now: u64, then: u64| now.saturating_sub(then) as f64 / 100.0;
        d.log(format!(
            "{phase}: the flood ran {seconds:.1} s ({:.1} MB/s through the window); CPU: window \
             {:.1} s ({:.1} s of it its main thread), daemon {:.1} s; probe samples in the first \
             {probed:.1} s",
            flood_mb as f64 / seconds.max(0.1),
            ticks(cpu(gui_pid), cpu_gui),
            ticks(main_thread(gui_pid), cpu_gui_main),
            ticks(cpu(daemon_pid), cpu_daemon)
        ));
        if !a11y {
            set_a11y(true);
            let back = d.refresh_app();
            d.log(format!("AT-SPI switched on again; the tree is back: {back}"));
        }
        let header =
            wait_for(60, || d.header_of(Some(&flood_pane), &command).filter(|h| !h.busy()));
        d.check(
            "H",
            &format!("{phase}: the flood finishes and its cell succeeded"),
            ended && header.as_ref().is_some_and(|h| h.is("succeeded")),
            format!("{}; {seconds:.1} s", label(&header)),
        );
        match (&idle_probe, &busy) {
            (Some((idle_ms, idle_lost)), Some((busy_ms, busy_lost)))
                if idle_ms.len() >= 10 && busy_ms.len() >= 10 =>
            {
                let (idle95, busy95) = (percentile(idle_ms, 0.95), percentile(busy_ms, 0.95));
                d.check(
                    "H",
                    &format!(
                        "{phase}: typing in the other notebook during the flood, p95 within twice \
                         the idle p95 (M-03 x 2, screen probe)"
                    ),
                    busy95 <= 2.0 * idle95,
                    format!(
                        "during: {}, {busy_lost} lost; idle: {}, {idle_lost} lost; ratio {:.2}",
                        summary(busy_ms),
                        summary(idle_ms),
                        busy95 / idle95.max(0.1)
                    ),
                );
            }
            _ => {
                d.check(
                    "H",
                    &format!(
                        "{phase}: typing in the other notebook during the flood was sampled with \
                         the screen probe"
                    ),
                    false,
                    format!(
                        "idle {:?} samples; during {:?} samples and {:?} keys whose glyph did not \
                         show within 3 s",
                        idle_probe.as_ref().map(|p| p.0.len()),
                        busy.as_ref().map(|p| p.0.len()),
                        busy.as_ref().map(|p| p.1)
                    ),
                );
            }
        }
        done = header;
    }
    // Where the window's time went: its frames, and GPUI's draw-and-present durations.
    let all = frames::read(&frame_log);
    let stderr = std::fs::read(d.stdio_log()).unwrap_or_default();
    for (part, from, to, first_byte, last_byte) in &parts {
        let stats = frames::stats(&all, *from, *to);
        d.log(format!("frames, {part}: {stats}"));
        d.checks.figure(&format!("frames {part}"), &stats);
        let slice = stderr
            .get(*first_byte as usize..(*last_byte as usize).min(stderr.len()))
            .map(String::from_utf8_lossy)
            .unwrap_or_default();
        d.log(format!(
            "GPUI's frame duration (draw and present), {part}: {}",
            frames::spread(&frames::frame_durations(&slice))
        ));
    }
    let growth = peak_daemon.saturating_sub(base_daemon) / (1 << 20);
    d.check(
        "H",
        "the daemon stays within its memory model (peak resident memory grew by less than 128 MiB)",
        growth < 128,
        format!(
            "daemon {} -> peak {} MiB; window {} -> peak {} MiB",
            base_daemon >> 20,
            peak_daemon >> 20,
            base_gui >> 20,
            peak_gui >> 20
        ),
    );
    d.shot("h-2-flood-done");

    let Some(cell) = done.map(|h| h.cell) else { return };
    let tail = wait_for(20, || {
        Some(d.outputs_of(Some(&flood_pane), &cell)).filter(|t| t.contains("flood-done"))
    });
    d.check(
        "H",
        "the finished cell shows its end: the last line is there",
        tail.is_some(),
        format!("{} characters of output text", tail.as_ref().map_or(0, String::len)),
    );

    d.focus_editor(&flood_pane);
    d.keys("ctrl+Home");
    let head_line = |text: &str| {
        text.lines()
            .find(|l| {
                l.starts_with("flood ")
                    && l.len() > 18
                    && l[6..17].chars().all(|c| c.is_ascii_digit())
            })
            .map(str::to_owned)
    };
    let text = wait_for(15, || {
        Some(d.outputs_of(Some(&flood_pane), &cell)).filter(|t| head_line(t).is_some())
    })
    .unwrap_or_else(|| d.outputs_of(Some(&flood_pane), &cell));
    if flood_mb > 500 {
        d.check(
            "H",
            "Ctrl+Home: the cell shows \"earlier output removed\" above its head (surface budget)",
            text.contains("earlier output removed"),
            format!("{} characters of output text", text.len()),
        );
    } else {
        d.log(format!("a flood of {flood_mb} MB is under the surface budget (500 MB): no earlier output removed is expected"));
    }
    let head = head_line(&text);
    d.check(
        "H",
        "Ctrl+Home: and its head, the first kept lines",
        head.is_some(),
        head.unwrap_or_default(),
    );
    let collapsed_id = format!("console.cell.{cell}.collapsed");
    let mut collapsed = wait_for(5, || d.within(Some(&flood_pane), &collapsed_id));
    let mut notches = 0;
    for _ in 0..25 {
        if collapsed.is_some() {
            break;
        }
        if let Some(pane) = d.pane(&flood_pane) {
            let (x, y) = d.screen_point(
                pane.rect.x + pane.rect.width / 2,
                pane.rect.y + pane.rect.height / 2,
            );
            d.desktop.wheel(x, y, true, 5);
            notches += 5;
        }
        collapsed = wait_for(2, || d.within(Some(&flood_pane), &collapsed_id));
    }
    d.check(
        "H",
        "and below the head, the collapsed cell says how many lines are hidden",
        collapsed.is_some(),
        format!(
            "{}; {notches} notches of the wheel",
            collapsed.map(|c| c.name).unwrap_or_default()
        ),
    );
    d.shot("h-3-collapsed");
    d.keys("ctrl+End");
    let end = wait_until(10, || d.outputs_of(Some(&flood_pane), &cell).contains("flood-done"));
    d.check("H", "Ctrl+End: the end of the cell again", end, "");

    d.keys("ctrl+f");
    let field = wait_until(10, || {
        d.tree().is_some_and(|tree| {
            tree.by_id(&format!("console.pane.{flood_pane}"))
                .and_then(|pane| tree.within(pane, "console.pane.find"))
                .and_then(|find| tree.within(find, "console.input-editor"))
                .is_some()
        })
    });
    d.check("H", "Ctrl+F opens the find bar", field, "");
    let search = Instant::now();
    d.type_text("needle-near-the-end");
    let status = wait_for(120, || {
        let name = d.within(Some(&flood_pane), "console.pane.find.status")?.name;
        name.starts_with("1 of 1").then_some(name)
    });
    d.check(
        "H",
        "search finds the line near the end",
        status.is_some(),
        format!(
            "{}; {:.1} s after the text was typed",
            status.clone().unwrap_or_else(|| d
                .within(Some(&flood_pane), "console.pane.find.status")
                .map(|s| s.name)
                .unwrap_or_default()),
            search.elapsed().as_secs_f64()
        ),
    );
    pause(2000);
    let shown = d.outputs_of(Some(&flood_pane), &cell);
    d.check(
        "H",
        "and the cell shows the line",
        shown.contains("needle-near-the-end"),
        format!("{} characters", shown.len()),
    );
    d.shot("h-4-search");
    d.keys("Escape");
    if let Some(screen) = d.live_screens(Some(&type_pane)).into_iter().next() {
        d.click(&screen);
    }
    d.type_text("exit()");
    d.keys("Return");
}

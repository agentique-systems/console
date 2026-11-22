//! The notebook window's scenarios on Linux (spec §18 A, C, D, E, F, G, O, R; the checks of
//! `tests/scenarios.ps1` with bash for PowerShell): one window session and reopened ones, the
//! default profile's kernel (the user's login shell, bash on the farm's builders).
//!
//! * **A** the first notebook: the editor has the focus; `git status` in a fresh repository is a
//!   cell with the exact command, its output, exit status 0, duration, directory.
//! * **F** `x=42`, then `ping localhost`; Ctrl+C in the live cell ends it; `$x` is still 42.
//! * **E** `python3`: typed lines are answered; Escape returns to the editor, where `echo
//!   queued` is queued; a click on the live cell and `exit()` end Python; the queued command
//!   runs.
//! * **D** `nvim notes.txt` fills the pane; `:q` returns to the document; one cell for that run.
//! * **G** `(sleep 2; echo done) &` finishes at once; "done" arrives in a background-output
//!   cell, not in the command's cell.
//! * **O** `ssh` to an SSH server on 127.0.0.1 that the test started: the cell is live until the
//!   connection ends; the remote side prints a title and asks for it back, and reads exactly
//!   the line typed, nothing injected.
//! * **C** `ping -c 30 localhost` runs and a draft is typed; the window is closed; the reopened
//!   window shows the same cells, the ping still live, then finished with the replies that came
//!   while no window was open, and the draft.
//! * **R** five notebooks with running loops; the daemon is killed; the window starts a new
//!   one; every session host and kernel is the same process, and every loop's cell finishes
//!   with all its lines (checked against the daemon's copy by the caller).
//!
//! On sway only Scenario A runs (the Wayland pass, M3 decision 2): there is no pointer device
//! there and the rest is the X11 run's.

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use super::desktop::Kind;
use super::driver::{Driver, starting, wait_for, wait_until};
use super::procs;

/// How many notebooks Scenario R runs, and how many lines each loop prints.
pub(crate) const R_KERNELS: usize = 5;
/// The lines of each loop of Scenario R.
pub(crate) const R_TICKS: u32 = 60;

/// The loop of Scenario R's notebook `n`, as typed.
pub(crate) fn r_loop(n: usize) -> String {
    format!("for i in $(seq 1 {R_TICKS}); do echo \"r{n} tick $i\"; sleep 0.5; done")
}

/// Runs the scenarios; returns the number of failed checks (0: all passed).
pub(crate) fn run(d: &mut Driver) -> usize {
    let repo = d.setup.repo.clone();
    if !Command::new("git").args(["init", "-q"]).arg(&repo).status().is_ok_and(|s| s.success()) {
        d.check("A", "git init of the scenario's repository", false, "");
        return d.finish();
    }
    if !d.start() {
        d.check("A", "the window opens", false, "no window or no accessibility tree");
        return d.finish();
    }
    d.log(format!("window of process {:?}", d.pid()));
    if !scenario_a(d, &repo) || d.desktop.kind == Kind::Sway {
        return d.finish();
    }
    scenario_f(d);
    scenario_e(d);
    scenario_d(d);
    scenario_g(d);
    scenario_o(d, &repo);
    scenario_c(d);
    scenario_r(d);
    d.finish()
}

fn scenario_a(d: &mut Driver, repo: &Path) -> bool {
    let header = wait_for(180, || {
        let name = d.name_of("console.pane.header");
        (name.contains("bash") && !starting(&name)).then_some(name)
    });
    d.check(
        "A",
        "a notebook opens with the default profile's kernel (bash)",
        header.is_some(),
        header.clone().unwrap_or_else(|| d.name_of("console.pane.header")),
    );
    let focused = wait_until(10, || d.editor_focused(None));
    d.check("A", "the input editor has the keyboard focus", focused, d.focused_id());
    d.shot("a-1-open");
    if header.is_none() {
        return false;
    }
    let cd = d.run_in(None, &format!("cd '{}'", repo.display()), 60);
    d.check("A", "cd runs", cd.as_ref().is_some_and(|h| h.is("succeeded")), label(&cd));
    let git = d.run_in(None, "git status", 60);
    let git_ok = git.as_ref().is_some_and(|h| {
        h.is("succeeded") && h.label.contains("directory: ") && h.label.contains("second")
    });
    d.check("A", "git status: exact command, exit 0, duration, directory", git_ok, label(&git));
    let text = git.as_ref().and_then(|git| {
        wait_for(20, || {
            d.output_of(None, &git.cell)
                .filter(|o| o.contains("On branch") && o.contains("No commits yet"))
        })
    });
    let shown = git.as_ref().and_then(|git| d.output_of(None, &git.cell)).unwrap_or_default();
    d.check("A", "git status: all of its output is in the cell", text.is_some(), shown);
    let ready = wait_until(10, || d.editor_focused(None));
    d.check("A", "the editor is ready for the next command", ready, d.focused_id());
    d.shot("a-2-git-status");
    true
}

fn scenario_f(d: &mut Driver) {
    let set = d.run_in(None, "x=42", 60);
    d.check("F", "a variable is set", set.as_ref().is_some_and(|h| h.is("succeeded")), label(&set));
    wait_until(10, || d.editor_focused(None));
    d.type_text("ping localhost");
    d.keys("Return");
    let ping = wait_for(30, || d.header_of(None, "ping localhost").filter(|h| h.is("running")));
    d.check("F", "ping runs in a live cell", ping.is_some(), label(&ping));
    let live = wait_for(20, || d.live_text(None).filter(|t| t.contains("bytes from")));
    d.check(
        "F",
        "its replies are on the live screen",
        live.is_some(),
        d.live_text(None).unwrap_or_default(),
    );
    d.check("F", "the live cell has the keyboard focus", !d.editor_focused(None), d.focused_id());
    d.shot("f-1-ping");
    d.keys("ctrl+c");
    let ended = wait_for(30, || d.header_of(None, "ping localhost").filter(|h| !h.is("running")));
    d.check("F", "Ctrl+C in the live cell ends the program", ended.is_some(), label(&ended));
    d.checks.known(
        "F",
        "the run shows Interrupted (the daemon decides the status)",
        ended.as_ref().is_some_and(|h| h.is("interrupted")),
        label(&ended),
    );
    let after = d.run_in(None, "echo \"x=$x\"", 60);
    let value = after
        .as_ref()
        .and_then(|h| wait_for(15, || d.output_of(None, &h.cell).filter(|o| o.contains("x=42"))));
    d.check(
        "F",
        "the kernel kept its state ($x is 42)",
        value.is_some(),
        value.unwrap_or_default(),
    );
    d.shot("f-2-after");
}

fn scenario_e(d: &mut Driver) {
    wait_until(10, || d.editor_focused(None));
    d.type_text("python3");
    d.keys("Return");
    let py = wait_for(30, || d.header_of(None, "python3").filter(|h| h.is("running")));
    d.check("E", "python3 runs in a live cell", py.is_some(), label(&py));
    let prompt = wait_for(30, || d.live_text(None).filter(|t| t.contains(">>>")));
    d.check(
        "E",
        "the live cell is focused and shows the prompt",
        prompt.is_some() && !d.editor_focused(None),
        d.focused_id(),
    );
    d.type_text("1+1");
    d.keys("Return");
    let answered =
        wait_for(15, || d.live_text(None).filter(|t| t.lines().any(|line| line.trim() == "2")));
    d.check(
        "E",
        "a typed line reaches Python and is answered",
        answered.is_some(),
        d.live_text(None).unwrap_or_default(),
    );
    d.shot("e-1-python");
    d.keys("Escape");
    let editor = wait_until(5, || d.editor_focused(None));
    d.check("E", "Escape moves the focus to the editor", editor, d.focused_id());
    d.type_text("echo queued");
    d.keys("Return");
    let queued = wait_for(15, || d.header_of(None, "echo queued").filter(|h| h.is("queued")));
    d.check("E", "a command submitted meanwhile is queued", queued.is_some(), label(&queued));
    d.shot("e-2-queued");
    if let Some(screen) = d.live_screens(None).into_iter().next() {
        d.click(&screen);
    }
    let live = wait_until(5, || !d.editor_focused(None));
    d.check("E", "a click moves the focus to the live cell", live, d.focused_id());
    d.type_text("exit()");
    d.keys("Return");
    let done = wait_for(30, || d.header_of(None, "python3").filter(|h| !h.is("running")));
    d.check(
        "E",
        "when Python exits its cell finishes",
        done.as_ref().is_some_and(|h| h.is("succeeded")),
        label(&done),
    );
    let ran = wait_for(30, || d.header_of(None, "echo queued").filter(|h| h.is("succeeded")));
    let echoed = ran
        .as_ref()
        .and_then(|h| wait_for(15, || d.output_of(None, &h.cell).filter(|o| o.contains("queued"))));
    d.check("E", "then the queued command runs", echoed.is_some(), label(&ran));
    d.shot("e-3-done");
}

fn scenario_d(d: &mut Driver) {
    wait_until(10, || d.editor_focused(None));
    d.type_text("nvim notes.txt");
    d.keys("Return");
    let full = wait_for(30, || d.by_id("console.pane.full-screen"));
    d.check("D", "nvim fills the pane", full.is_some(), "");
    std::thread::sleep(Duration::from_millis(800));
    if let Some(full) = &full {
        let text = d.text(full).unwrap_or_default();
        d.check(
            "D",
            "the full-screen program's screen is readable (AT-SPI text)",
            text.contains("notes.txt") || text.contains('~'),
            text,
        );
    }
    d.shot("d-1-nvim");
    d.type_text(":q");
    d.keys("Return");
    let back = wait_until(20, || d.by_id("console.pane.full-screen").is_none());
    d.check("D", "after :q the document returns", back, "");
    let nvim = wait_for(20, || d.header_of(None, "nvim notes.txt").filter(|h| h.is("succeeded")));
    let count =
        d.headers(None).iter().filter(|h| h.label.contains("command: \"nvim notes.txt\"")).count();
    d.check(
        "D",
        "the cell is finished, and it is the only one of that run",
        nvim.is_some() && count == 1,
        format!("{}; cells: {count}", label(&nvim)),
    );
    let frames = nvim.as_ref().and_then(|h| d.output_of(None, &h.cell)).unwrap_or_default();
    d.checks.known(
        "D",
        "its output holds no screen of nvim and nothing of earlier runs",
        !(frames.contains("On branch")
            || frames.contains("bytes from")
            || frames.lines().any(|l| l.trim_start().starts_with('~'))),
        &frames,
    );
    d.shot("d-2-after");
}

fn scenario_g(d: &mut Driver) {
    wait_until(10, || d.editor_focused(None));
    let command = "(sleep 2; echo done) &";
    d.type_text(command);
    let began = Instant::now();
    d.keys("Return");
    let cell = wait_for(30, || d.header_of(None, command).filter(|h| !h.busy()));
    let took = began.elapsed().as_secs_f64();
    d.check(
        "G",
        "the cell finishes at once, before the background job prints",
        cell.is_some() && took < 1.8,
        format!("after {took:.2} s: {}", label(&cell)),
    );
    d.shot("g-2-finished");
    let Some(cell) = cell else { return };
    let background = wait_for(20, || {
        d.all_outputs()
            .into_iter()
            .find(|(id, text)| id != &cell.cell && text.lines().any(|l| l.trim() == "done"))
    });
    d.check(
        "G",
        "\"done\" appears in a background-output cell",
        background.is_some(),
        background.as_ref().map(|(_, t)| t.clone()).unwrap_or_default(),
    );
    let inside = d.output_of(None, &cell.cell).unwrap_or_default();
    d.check(
        "G",
        "\"done\" is not inside the command cell",
        !inside.lines().any(|l| l.trim() == "done"),
        inside,
    );
    d.shot("g-3-background");
}

/// Scenario O's remote side: prints a title, asks for it back (CSI 21t) and for the clipboard
/// (OSC 52 read), then reads one line and reports it in hexadecimal.
const REMOTE_SCRIPT: &str = r#"printf 'ck-remote-ready\n'
printf '\033]0;ck-remote-title\007\033[21t\033]52;c;?\007'
IFS= read -r -t 60 line
printf 'ck-remote-got %s\n' "$(printf '%s' "$line" | od -An -tx1 | tr -d ' \n')"
"#;

fn scenario_o(d: &mut Driver, repo: &Path) {
    let dir = repo.join("ssh");
    let server = match SshServer::start(&dir) {
        Ok(server) => server,
        Err(why) => {
            d.check("O", "an SSH server on 127.0.0.1 for the scenario", false, why);
            return;
        }
    };
    let script = dir.join("remote.sh");
    if std::fs::write(&script, REMOTE_SCRIPT).is_err() {
        d.check("O", "the remote side's script is written", false, "");
        return;
    }
    let command =
        format!("ssh -F '{}' ck-host 'bash {}'", server.config.display(), script.display());
    wait_until(10, || d.editor_focused(None));
    d.type_text(&command);
    d.keys("Return");
    let live = wait_for(30, || d.header_of(None, &command).filter(|h| h.is("running")));
    d.check("O", "ssh runs in a live cell", live.is_some(), label(&live));
    let ready = wait_for(30, || d.live_text(None).filter(|t| t.contains("ck-remote-ready")));
    d.check(
        "O",
        "the remote side answers on the live screen",
        ready.is_some(),
        d.live_text(None).unwrap_or_default(),
    );
    std::thread::sleep(Duration::from_secs(2));
    let still = d.header_of(None, &command);
    d.check(
        "O",
        "the cell stays live while the connection lasts",
        still.as_ref().is_some_and(|h| h.is("running")),
        label(&still),
    );
    d.shot("o-1-ssh");
    d.type_text("bye");
    d.keys("Return");
    let ended = wait_for(30, || d.header_of(None, &command).filter(|h| !h.busy()));
    d.check(
        "O",
        "the cell finishes when the connection ends",
        ended.as_ref().is_some_and(|h| h.is("succeeded")),
        format!("{}; sshd: {}", label(&ended), server.log_tail()),
    );
    let output = ended.as_ref().map(|h| d.outputs_of(None, &h.cell)).unwrap_or_default();
    let got = output
        .lines()
        .find_map(|line| line.trim().strip_prefix("ck-remote-got ").map(str::to_owned));
    // "bye" is 62 79 65: anything before it would be an answer injected into the input.
    d.check(
        "O",
        "the remote side read exactly the typed line: no title, clipboard or other answer injected",
        got.as_deref() == Some("627965"),
        format!("{got:?} in {output:?}"),
    );
    d.shot("o-2-ended");
}

fn scenario_c(d: &mut Driver) {
    wait_until(10, || d.editor_focused(None));
    let command = "ping -c 30 localhost";
    d.type_text(command);
    d.keys("Return");
    let long = wait_for(30, || d.header_of(None, command).filter(|h| h.is("running")));
    d.check("C", "a long command runs", long.is_some(), label(&long));
    std::thread::sleep(Duration::from_secs(2));
    d.keys("Escape");
    wait_until(5, || d.editor_focused(None));
    d.type_text("echo draft-kept");
    std::thread::sleep(Duration::from_millis(1500));
    let before: Vec<String> = d.headers(None).into_iter().map(|h| h.cell).collect();
    d.shot("c-1-before-close");
    let closed = d.close();
    d.check("C", "the window closes by itself", closed, "");
    std::thread::sleep(Duration::from_secs(3));
    let reopen = Instant::now();
    if !d.start() {
        d.check("C", "the window opens again", false, "");
        return;
    }
    let again = wait_for(60, || d.header_of(None, command));
    let restore_ms = reopen.elapsed().as_millis();
    d.checks.figure("restore_ms", restore_ms);
    let after: Vec<String> = d.headers(None).into_iter().map(|h| h.cell).collect();
    let same = !after.is_empty()
        && after.iter().all(|cell| before.contains(cell))
        && after.last() == before.last();
    d.check(
        "C",
        "the reopened window shows the same cells",
        again.is_some() && same,
        format!(
            "after {restore_ms} ms (window start included): {} cells in view, {} before",
            after.len(),
            before.len()
        ),
    );
    d.check(
        "C",
        "the command kept running while no window was open",
        again.as_ref().is_some_and(|h| h.is("running")),
        label(&again),
    );
    let draft = wait_for(15, || d.editor_text(None).filter(|t| t == "echo draft-kept"));
    d.check("C", "the draft is restored", draft.is_some(), d.editor_text(None).unwrap_or_default());
    d.shot("c-2-reopened");
    let done = wait_for(60, || d.header_of(None, command).filter(|h| h.is("succeeded")));
    let replies = done.as_ref().and_then(|h| {
        wait_for(20, || {
            let text = d.outputs_of(None, &h.cell);
            (text.matches("bytes from").count() >= 10).then_some(text)
        })
    });
    d.check(
        "C",
        "its output includes what came while no window was open",
        replies.is_some(),
        label(&done),
    );
    d.shot("c-3-finished");
    // Back to the editor for what follows.
    if let Some(editor) = d.by_id("console.input-editor") {
        d.click(&editor);
    }
    d.keys("ctrl+a");
    d.keys("BackSpace");
}

fn scenario_r(d: &mut Driver) {
    // Five notebooks: the first, two to its right (Ctrl+Shift+N, the login shell's profile
    // first), and one below each of the right two (Alt+Shift+S).
    let Some(first) = d.panes().into_iter().next() else {
        d.check("R", "the first notebook is there", false, d.pane_headers());
        return;
    };
    let mut panes = vec![first.id.clone()];
    for _ in 0..2 {
        d.keys("ctrl+shift+n");
        wait_until(10, || d.by_id("console.dialog").is_some());
        d.keys("Return");
        let known: Vec<&str> = panes.iter().map(String::as_str).collect();
        match d.wait_new_pane(&known, "bash", 120) {
            Some(pane) => panes.push(pane.id),
            None => break,
        }
    }
    for at in [1, 2] {
        let Some(pane) = panes.get(at).cloned() else { break };
        d.focus_editor(&pane);
        d.keys("alt+shift+s");
        let known: Vec<&str> = panes.iter().map(String::as_str).collect();
        if let Some(new) = d.wait_new_pane(&known, "bash", 120) {
            panes.push(new.id);
        }
    }
    d.check("R", "five notebooks with bash kernels", panes.len() == R_KERNELS, d.pane_headers());
    if panes.len() != R_KERNELS {
        d.shot("r-0-failed");
        return;
    }
    for (n, pane) in panes.iter().enumerate() {
        d.focus_editor(pane);
        d.type_text(&r_loop(n + 1));
        d.keys("Return");
    }
    let running = wait_until(30, || {
        panes.iter().enumerate().all(|(n, pane)| {
            d.header_of(Some(pane), &r_loop(n + 1)).is_some_and(|h| h.is("running"))
        })
    });
    d.check("R", "each runs a loop in a live cell", running, d.pane_headers());
    std::thread::sleep(Duration::from_secs(4));
    d.shot("r-1-before-kill");
    let survivors = procs::hosts_and_kernels();
    let hosts = survivors.keys().filter(|k| k.starts_with("console-host/")).count();
    d.check(
        "R",
        "a session host for every kernel",
        hosts >= R_KERNELS,
        survivors.keys().cloned().collect::<Vec<_>>().join(" "),
    );
    let consoled = d.setup.exe.with_file_name("consoled");
    let old = procs::daemons(&consoled, &d.setup.channel);
    d.check("R", "one daemon serves them", old.len() == 1, format!("{old:?}"));
    let Some(&old_pid) = old.first() else { return };
    procs::kill(old_pid);
    let killed = Instant::now();
    let new = wait_for(90, || {
        procs::daemons(&consoled, &d.setup.channel).into_iter().find(|pid| *pid != old_pid)
    });
    d.check(
        "R",
        "the window starts a new daemon by itself",
        new.is_some(),
        format!("old {old_pid}, new {new:?}"),
    );
    let back = wait_until(120, || {
        let shown = d.panes();
        shown.len() == R_KERNELS
            && shown
                .iter()
                .all(|pane| !starting(&pane.header) && !pane.header.contains("reconnect"))
    });
    d.check(
        "R",
        "the window shows the five notebooks again",
        back,
        format!("{}; {} s after the kill", d.pane_headers(), killed.elapsed().as_secs()),
    );
    let now = procs::hosts_and_kernels();
    let gone = procs::missing(&survivors, &now);
    d.check(
        "R",
        "every session host and kernel is the same process",
        gone.is_empty(),
        format!("gone: {gone:?}"),
    );
    d.shot("r-2-after-kill");
    let finished = wait_until(120, || {
        panes.iter().enumerate().all(|(n, pane)| {
            d.header_of(Some(pane), &r_loop(n + 1)).is_some_and(|h| h.is("succeeded"))
        })
    });
    d.check("R", "every loop's cell finishes", finished, d.pane_headers());
    let tails: Vec<bool> = panes
        .iter()
        .enumerate()
        .map(|(n, pane)| {
            let last = format!("r{} tick {R_TICKS}", n + 1);
            wait_for(10, || {
                let header = d.header_of(Some(pane), &r_loop(n + 1))?;
                d.outputs_of(Some(pane), &header.cell).contains(&last).then_some(())
            })
            .is_some()
        })
        .collect();
    d.check("R", "every cell shows its last line", tails.iter().all(|t| *t), format!("{tails:?}"));
    d.shot("r-3-finished");
}

/// The label of a header found, or "(none)".
fn label(header: &Option<super::driver::Header>) -> String {
    header.as_ref().map_or_else(|| "(none)".to_owned(), |h| h.label.clone())
}

/// An SSH server on 127.0.0.1 that the test started as its own user (as
/// `apps/console-host/tests/full.rs` does): its own host key, key authentication with a key made
/// here only, listening on loopback; the client's configuration names everything, so no file
/// of the user's `~/.ssh` is read or written.
struct SshServer {
    /// The client configuration with the host alias `ck-host`.
    config: std::path::PathBuf,
    log: std::path::PathBuf,
    child: Child,
}

impl SshServer {
    fn start(dir: &Path) -> Result<SshServer, String> {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        for key in ["host_key", "client_key"] {
            let ok = Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-C", "ck", "-f"])
                .arg(dir.join(key))
                .stdin(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if !ok {
                return Err("ssh-keygen failed".into());
            }
        }
        std::fs::copy(dir.join("client_key.pub"), dir.join("authorized_keys"))
            .map_err(|e| e.to_string())?;
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .map_err(|e| e.to_string())?
            .port();
        let server_config = format!(
            "Port {port}\nListenAddress 127.0.0.1\nHostKey {}\nPidFile {}\nAuthorizedKeysFile {}\n\
             PubkeyAuthentication yes\nPasswordAuthentication no\nKbdInteractiveAuthentication no\n\
             StrictModes no\nPermitUserEnvironment no\nUsePAM no\nLogLevel VERBOSE\n",
            dir.join("host_key").display(),
            dir.join("sshd.pid").display(),
            dir.join("authorized_keys").display(),
        );
        std::fs::write(dir.join("sshd_config"), server_config).map_err(|e| e.to_string())?;
        let log = dir.join("sshd.log");
        let child = Command::new("/usr/sbin/sshd")
            .args(["-D", "-e", "-f"])
            .arg(dir.join("sshd_config"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).map_err(|e| e.to_string())?)
            .spawn()
            .map_err(|e| format!("sshd: {e}"))?;
        let mut server = SshServer { config: dir.join("ssh_config"), log, child };
        let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let deadline = Instant::now() + Duration::from_secs(20);
        while std::net::TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_err() {
            if Instant::now() > deadline || matches!(server.child.try_wait(), Ok(Some(_))) {
                return Err(format!("sshd did not listen on {address}: {}", server.log_tail()));
            }
        }
        let client_config = format!(
            "Host ck-host\n  HostName 127.0.0.1\n  Port {port}\n  IdentityFile {}\n  IdentitiesOnly yes\n  \
             UserKnownHostsFile {}\n  GlobalKnownHostsFile {}\n  StrictHostKeyChecking no\n  \
             BatchMode yes\n  LogLevel ERROR\n  RequestTTY force\n",
            dir.join("client_key").display(),
            dir.join("known_hosts").display(),
            dir.join("global_known_hosts").display(),
        );
        std::fs::write(&server.config, client_config).map_err(|e| e.to_string())?;
        Ok(server)
    }

    fn log_tail(&self) -> String {
        let text = std::fs::read_to_string(&self.log).unwrap_or_default();
        let lines: Vec<&str> = text.lines().collect();
        lines[lines.len().saturating_sub(5)..].join(" | ")
    }
}

impl Drop for SshServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

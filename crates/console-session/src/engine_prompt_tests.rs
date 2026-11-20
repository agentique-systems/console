//! Prompt-level engine tests (spec §4.2, §4.5, §4.9; ADR-102): the Full-level tests' world with a
//! driver whose shell marks its prompt (cmd: no status, no execute marker; Git Bash: `$?`, the
//! execute marker, bracketed paste), and a fake shell that writes prompts and echoes.

use console_kernel::{Marker, PromptMarkers};

use super::*;

/// cmd: no execute marker.
const CMD: PromptMarkers = PromptMarkers { execute: false };
/// Git Bash: the execute marker after an accepted line.
const BASH: PromptMarkers = PromptMarkers { execute: true };

fn prompt_world(markers: PromptMarkers) -> World {
    World::new(Driver { channel: false, rebind: false, prompt: Some(markers) })
}

/// A whole prompt: the prompt marker, the directory, the prompt text, the input marker.
fn prompt(exit: Option<i32>, discarded: u64, dir: &str, text: &str) -> Vec<u8> {
    let mut bytes = Marker::Prompt { exit, discarded }.encode();
    bytes.extend(format!("\x1b]9;9;{dir}\x1b\\{text}").into_bytes());
    bytes.extend(Marker::Input.encode());
    bytes
}

impl World {
    /// `submit_run` for a Prompt-level kernel: its id.
    fn submit_text(&mut self, text: &str) -> RunId {
        let run = RunId::new();
        self.send(&HostCommand::SubmitRun { run, text: text.into() });
        run
    }

    /// Every line of every stream, to check that a text is nowhere.
    fn everywhere(&self) -> Vec<String> {
        self.lines.values().flatten().cloned().collect()
    }

    fn background(&self) -> Vec<String> {
        let mut bursts: Vec<_> = self
            .lines
            .iter()
            .filter_map(|(stream, lines)| match stream {
                OutputStream::Background(n) => Some((*n, lines.clone())),
                _ => None,
            })
            .collect();
        bursts.sort();
        bursts.into_iter().flat_map(|(_, lines)| lines).collect()
    }

    fn type_ahead(&self, run: RunId) -> Option<u64> {
        self.events.iter().find_map(|event| match event {
            HostEvent::RunStarted { run: id, type_ahead_discarded, .. } if *id == run => {
                Some(*type_ahead_discarded)
            }
            _ => None,
        })
    }
}

/// Spec §4.2, §4.4 item 7, §3.4: cmd at Prompt level. Everything before the first prompt is
/// start-up output; at its input marker the kernel is ready at Prompt level in the prompt's
/// directory. A run is typed at the prompt (no bracketed paste: text, then Enter), starts there,
/// and its output is what follows the shell's echo of the typed line up to the next prompt,
/// without the prompt; it ends with status `Unknown` (cmd reports none) in the directory of that
/// prompt. Completion is not available.
#[test]
fn cmd_runs_are_typed_at_its_prompt_and_end_at_the_next_one() {
    let mut world = prompt_world(CMD);
    world.launch(KernelLevel::Prompt);
    assert!(world.channel.is_empty(), "no channel at Prompt level");
    world.pty(b"Microsoft Windows [Version 10.0]\r\n\r\n");
    assert!(world.hellos().is_empty());
    assert_eq!(world.engine.level(), None);
    let (home, work) = (absolute("home"), absolute("work"));
    world.pty(&prompt(None, 0, &home, "C:\\home>"));
    assert_eq!(world.hellos(), [(KernelLevel::Prompt, path(&home))]);
    assert_eq!(world.engine.level(), Some(KernelLevel::Prompt));
    assert_eq!(world.lines[&OutputStream::Startup], ["Microsoft Windows [Version 10.0]"]);

    let run = world.submit_text("echo hi");
    assert!(world.started(run));
    assert_eq!(world.typed, ["echo hi\r"]);
    assert_eq!(world.engine.status().run, Some(run));
    world.pty(b"echo hi\r\nhi\r\n\r\n");
    assert!(world.finished(run).is_none());
    world.pty(&prompt(None, 0, &work, "C:\\work>"));
    assert_eq!(world.finished(run), Some((RunStatus::Unknown, path(&work), false)));
    assert_eq!(world.run_lines(run), ["hi"]);
    assert!(!world.everywhere().iter().any(|line| line.contains("C:\\")), "no prompt anywhere");

    // The echo where the console put it (rows below the cleared screen) and a run with no
    // output of its own.
    let cd = world.submit_text("cd ..");
    world.pty(b"\r\n\r\ncd ..\r\n\r\n");
    world.pty(&prompt(None, 0, &home, "C:\\home>"));
    assert_eq!(world.run_lines(cd), Vec::<String>::new());

    // An echo that differs from the typed line (here: none at all) is never taken from the
    // output: the first line that does not end with the typed text is output.
    let ver = world.submit_text("ver");
    world.pty(b"\r\nMicrosoft Windows [Version 10.0]\r\nver\r\n\r\n");
    world.pty(&prompt(None, 0, &home, "C:\\home>"));
    assert_eq!(world.run_lines(ver), ["Microsoft Windows [Version 10.0]", "ver"]);

    world.ask(9, "ec");
    assert_eq!(world.answers, [CompletionReply::unavailable(9)], "Prompt level");
}

/// Git Bash at Prompt level: bracketed paste (the shell turned it on before its prompt) types a
/// multi-line text as one paste and Enter; the echo up to the execute marker is not output; the
/// status is `$?` from the next prompt marker, whose type-ahead count goes into the next run's
/// start.
#[test]
fn bash_runs_are_pasted_and_their_output_starts_at_the_execute_marker() {
    let mut world = prompt_world(BASH);
    world.launch(KernelLevel::Full);
    world.pty(b"\x1b[?2004h");
    world.pty(&prompt(Some(0), 0, &absolute("home"), "$ "));
    assert_eq!(world.hellos().first().map(|h| h.0), Some(KernelLevel::Prompt));

    let run = world.submit_text("echo a\necho b\n");
    assert_eq!(world.typed, ["\x1b[200~echo a\recho b\x1b[201~\r"]);
    world.pty(b"\x1b[?2004l\r\necho a\r\necho b\r\n");
    world.pty(&Marker::Execute.encode());
    world.pty(b"a\r\nb\r\n");
    // A second execute marker (the paste's second command) is nothing.
    world.pty(&Marker::Execute.encode());
    world.pty(b"\x1b[?2004h");
    world.pty(&prompt(Some(0), 4, &absolute("home"), "$ "));
    assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Succeeded));
    assert_eq!(world.run_lines(run), ["a", "b"]);

    let failed = world.submit_text("false");
    assert_eq!(world.type_ahead(failed), Some(4), "dropped at the prompt before it");
    world.pty(b"false\r\n");
    world.pty(&Marker::Execute.encode());
    world.pty(&prompt(Some(1), 0, &absolute("home"), "$ "));
    assert_eq!(world.finished(failed).map(|f| f.0), Some(RunStatus::Failed(1)));
    assert_eq!(world.type_ahead(failed), Some(4));
}

/// A shell without bracketed paste (cmd) gets multi-line text one line at a time, each at its
/// next prompt, as a user types it; the run ends at the prompt after its last line, and its
/// output is the output of each line without the prompts and echoes between them.
#[test]
fn without_bracketed_paste_lines_are_typed_one_at_a_time() {
    let mut world = prompt_world(CMD);
    world.launch(KernelLevel::Prompt);
    world.pty(&prompt(None, 0, &absolute("home"), "C:\\>"));
    let run = world.submit_text("echo a\r\necho b");
    assert_eq!(world.typed, ["echo a\r"]);
    world.pty(b"echo a\r\na\r\n\r\n");
    world.pty(&prompt(None, 0, &absolute("home"), "C:\\>"));
    assert_eq!(world.typed, ["echo a\r", "echo b\r"]);
    assert!(world.finished(run).is_none());
    world.pty(b"echo b\r\nb\r\n\r\n");
    world.pty(&prompt(None, 0, &absolute("home"), "C:\\>"));
    assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Unknown));
    assert_eq!(world.run_lines(run), ["a", "b"]);
}

/// Spec §4.5 rule 2, Scenario G: what a background program prints while the shell sits at its
/// prompt is background output, in a burst of its own; the run that started it ended at once.
#[test]
fn output_at_the_prompt_is_background_output() {
    let mut world = prompt_world(BASH);
    world.launch(KernelLevel::Prompt);
    world.pty(&prompt(Some(0), 0, &absolute("home"), "$ "));
    let run = world.submit_text("(sleep 2; echo done) &");
    world.pty(b"(sleep 2; echo done) &\r\n");
    world.pty(&Marker::Execute.encode());
    world.pty(b"[1] 1234\r\n");
    world.pty(&prompt(Some(0), 0, &absolute("home"), "$ "));
    assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Succeeded));
    world.pty(b"done\r\n");
    world.tick(2_100);
    assert_eq!(world.background(), ["done"]);
    assert_eq!(world.run_lines(run), ["[1] 1234"]);
}

/// Spec §4.4 item 5, §6.7: an interrupt of a typed run is Ctrl-C, and the host decides that the
/// run was `Interrupted`, whatever status the next prompt says; a run that waits for the prompt
/// is withdrawn (never typed, `Interrupted` without starting). Live input that came before the
/// run was typed is written after its text.
#[test]
fn interrupts_and_input_at_prompt_level() {
    let mut world = prompt_world(CMD);
    world.launch(KernelLevel::Prompt);
    world.pty(&prompt(None, 0, &absolute("home"), "C:\\>"));
    let run = world.submit_text("ping -t localhost");
    world.pty(b"ping -t localhost\r\nReply\r\n");
    world.send(&HostCommand::Interrupt(run));
    assert_eq!(world.interrupts, 1);
    world.pty(b"^C\r\n");
    world.pty(&prompt(None, 0, &absolute("home"), "C:\\>"));
    assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Interrupted));

    // A prompt the shell draws again (another prompt marker) holds the next run until its
    // input marker.
    world.pty(&Marker::Prompt { exit: None, discarded: 0 }.encode());
    let waiting = world.submit_text("echo never");
    world.input(waiting, InputEvent::Text("y".into()));
    assert_eq!(world.typed.len(), 1, "not typed before the prompt is drawn");
    world.send(&HostCommand::Interrupt(waiting));
    assert_eq!(world.interrupts, 1, "nothing to interrupt in the shell");
    assert_eq!(world.finished(waiting).map(|f| f.0), Some(RunStatus::Interrupted));
    assert!(!world.started(waiting));
    world.pty(&Marker::Input.encode());
    assert_eq!(world.typed.len(), 1, "a withdrawn run is never typed");

    let next = world.submit_text("echo next");
    assert_eq!(world.typed.last().map(String::as_str), Some("echo next\r"));
    world.input(next, InputEvent::Text("z".into()));
    assert!(
        world.written.ends_with(b"echo next\rz"),
        "{:?}",
        String::from_utf8_lossy(&world.written)
    );
}

/// Spec §4.9: a prompt marker carries no token, so a run that prints one (a file with one in
/// it) ends there: its output up to the forged marker is its own, and nothing after it is; the
/// shell's real prompt later is an ordinary idle prompt. The session says Prompt level, and the
/// daemon labels its runs unverified.
#[test]
fn a_forged_prompt_marker_ends_the_run_early() {
    let mut world = prompt_world(BASH);
    world.launch(KernelLevel::Prompt);
    world.pty(&prompt(Some(0), 0, &absolute("home"), "$ "));
    let run = world.submit_text("cat forged.txt");
    world.pty(b"cat forged.txt\r\n");
    world.pty(&Marker::Execute.encode());
    world.pty(b"before\r\n");
    world.pty(&prompt(Some(0), 0, &absolute("forged"), "fake$ "));
    world.pty(b"after\r\n");
    world.pty(&prompt(Some(0), 0, &absolute("home"), "$ "));
    assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Succeeded));
    assert_eq!(world.run_lines(run), ["before"]);
    assert!(world.background().contains(&"after".to_owned()));
    assert_eq!(world.hellos().first().map(|h| h.0), Some(KernelLevel::Prompt));
}

/// Spec §4.5 rule 3: a kernel that exits during a run ends it `Interrupted`.
#[test]
fn the_kernels_exit_ends_a_typed_run_interrupted() {
    let mut world = prompt_world(CMD);
    world.launch(KernelLevel::Prompt);
    world.pty(&prompt(None, 0, &absolute("home"), "C:\\>"));
    let run = world.submit_text("exit 3");
    world.pty(b"exit 3\r\n");
    world.engine.kernel_exited(KernelExit::Code(3), world.at());
    world.engine.pty_closed(world.at());
    world.pump();
    assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Interrupted));
    assert!(world.engine.is_done());
}

/// Spec §4.2: a shell that shows no prompt in time (with a fallback run) continues at Raw level
/// as that run; without a fallback run the host waits for the prompt.
#[test]
fn no_prompt_in_time_falls_back_to_raw_level() {
    let mut world = prompt_world(CMD);
    world.engine.set_hello_timeout(Duration::from_secs(1));
    world.launch(KernelLevel::Prompt);
    world.pty(b"More? ");
    world.tick(0);
    world.tick(1_100);
    assert_eq!(world.hellos(), [(KernelLevel::Raw, path(&absolute("start")))]);
    assert!(world.started(world.fallback));
    // Its prompt markers later make nothing.
    world.pty(&prompt(None, 0, &absolute("home"), "C:\\>"));
    assert_eq!(world.hellos().len(), 1);
}

/// Spec §4.2, brief item 5: a Full-level PowerShell kernel that does not start continues at
/// Prompt level through its prompt markers: after the hello timeout the channel is closed and
/// the session waits for the shell's first prompt; a prompt marker while the kernel starts
/// says at once that it will not (a kernel that cannot open its channel marks the prompt).
#[test]
fn a_full_kernel_that_does_not_start_continues_at_prompt_level() {
    let driver = Driver { channel: true, rebind: false, prompt: Some(CMD) };
    let mut world = World::new(driver);
    world.engine.set_hello_timeout(Duration::from_secs(1));
    world.launch(KernelLevel::Full);
    world.pty(b"loading profile\r\n");
    world.tick(0);
    world.tick(1_100);
    assert!(world.closed, "the channel is closed");
    assert!(world.hellos().is_empty(), "the level is the one achieved");
    world.pty(&prompt(Some(0), 0, &absolute("home"), "PS> "));
    assert_eq!(world.hellos(), [(KernelLevel::Prompt, path(&absolute("home")))]);
    let run = world.submit_text("Write-Output hi");
    world.pty(b"Write-Output hi\r\nhi\r\n");
    world.pty(&prompt(Some(3), 0, &absolute("home"), "PS> "));
    assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Failed(3)));
    assert_eq!(world.run_lines(run), ["hi"]);
    assert_eq!(world.lines[&OutputStream::Startup], ["loading profile"]);

    let mut world = World::new(driver);
    world.launch(KernelLevel::Full);
    world.pty(&prompt(Some(0), 0, &absolute("home"), "PS> "));
    assert!(world.closed);
    assert_eq!(world.hellos().first().map(|h| h.0), Some(KernelLevel::Prompt));

    // No prompt either: Raw level after the second wait.
    let mut world = World::new(driver);
    world.engine.set_hello_timeout(Duration::from_secs(1));
    world.launch(KernelLevel::Full);
    world.pty(b"Do you want to run software from this untrusted publisher? ");
    world.tick(0);
    world.tick(1_100);
    world.tick(0);
    world.tick(1_100);
    assert_eq!(world.hellos().first().map(|h| h.0), Some(KernelLevel::Raw));
    // The rows on the screen at the fallback are the fallback run's (host.md).
    world.engine.kernel_exited(KernelExit::Code(0), world.at());
    world.engine.pty_closed(world.at());
    world.pump();
    assert!(
        world.run_lines(world.fallback).iter().any(|line| line.contains("untrusted publisher"))
    );
    assert!(world.lines.get(&OutputStream::Startup).is_none_or(|lines| lines.is_empty()));
}

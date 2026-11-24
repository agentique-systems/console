//! Prompt-level engine tests (spec §4.2, §4.5, §4.9; ADR-102): the Full-level tests' world with a
//! driver whose shell marks its prompt (cmd: no status, no nonce, no execute marker; Git Bash:
//! `$?`, the nonce, the execute marker, bracketed paste; PowerShell: `$?`, the nonce), and a fake
//! shell that writes prompts and echoes.

use console_kernel::{Marker, PromptMarkers, Token};

use super::super::prompt::{PROMPT_DRAW_LIMIT, PROMPT_QUIET, RESIZE_HOLD_LIMIT};
use super::*;

/// cmd: no nonce, no execute marker; `More? ` for a continued line.
const CMD: PromptMarkers =
    PromptMarkers { execute: false, nonce: false, continuation: Some("More? ") };
/// Git Bash: the nonce and the execute marker after an accepted line.
const BASH: PromptMarkers = PromptMarkers { execute: true, nonce: true, continuation: None };
/// PowerShell whose kernel did not start: the nonce; `>> ` for a continued line.
const PS: PromptMarkers = PromptMarkers { execute: false, nonce: true, continuation: Some(">> ") };

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).expect("a short duration")
}

/// A fake shell's markers: bash's and PowerShell's carry the session's nonce, cmd's none.
struct Shell {
    markers: PromptMarkers,
    nonce: Option<Token>,
}

impl Shell {
    fn new(markers: PromptMarkers) -> Self {
        let nonce = markers.nonce.then(|| Token::generate().expect("a nonce"));
        Self { markers, nonce }
    }

    /// A whole prompt: the prompt marker, the directory, the prompt text, the input marker.
    fn prompt(&self, exit: Option<i32>, discarded: u64, dir: &str, text: &str) -> Vec<u8> {
        prompt_with(exit, discarded, dir, text, self.nonce.as_ref())
    }

    fn execute(&self) -> Vec<u8> {
        Marker::Execute { nonce: self.nonce.clone() }.encode()
    }

    /// A world whose shell showed its first prompt (in `home`) and was quiet after it: ready,
    /// and the next run is typed at once.
    fn ready(&self) -> World {
        let mut world = prompt_world(self.markers);
        world.launch(KernelLevel::Prompt);
        world.pty(&self.prompt(self.nonce.is_some().then_some(0), 0, &home(), "$ "));
        world.quiet();
        assert_eq!(world.engine.level(), Some(KernelLevel::Prompt));
        world
    }
}

/// A whole prompt with `nonce` (a forged one, when it is not the session's).
fn prompt_with(
    exit: Option<i32>,
    discarded: u64,
    dir: &str,
    text: &str,
    nonce: Option<&Token>,
) -> Vec<u8> {
    let mut bytes = Marker::Prompt { exit, discarded, nonce: nonce.cloned() }.encode();
    bytes.extend(format!("\x1b]9;9;{dir}\x1b\\{text}").into_bytes());
    bytes.extend(Marker::Input { nonce: nonce.cloned() }.encode());
    bytes
}

fn prompt_world(markers: PromptMarkers) -> World {
    World::new(Driver { channel: false, rebind: false, prompt: Some(markers) })
}

fn home() -> String {
    absolute("home")
}

impl World {
    /// `submit_run` for a Prompt-level kernel: its id.
    fn submit_text(&mut self, text: &str) -> RunId {
        let run = RunId::new();
        self.send(&HostCommand::SubmitRun { run, text: text.into() });
        run
    }

    /// The terminal stays quiet for [`PROMPT_QUIET`].
    fn quiet(&mut self) {
        self.tick(millis(PROMPT_QUIET));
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
/// start-up output; once that prompt has settled (its input marker is the last thing shown and
/// the terminal stays quiet for [`PROMPT_QUIET`]) the kernel is ready at Prompt level in the
/// prompt's directory. A run is typed at a settled prompt (no bracketed paste: text, then
/// Enter), starts there, and its output is what follows the shell's echo of the typed line up
/// to the next prompt, without the prompt; it ends with status `Unknown` (cmd reports none) in
/// the directory of that prompt once it has settled. Completion is not available.
#[test]
fn cmd_runs_are_typed_at_a_settled_prompt_and_end_at_the_next_one() {
    let shell = Shell::new(CMD);
    let mut world = prompt_world(CMD);
    world.launch(KernelLevel::Prompt);
    assert!(world.channel.is_empty(), "no channel at Prompt level");
    world.pty(b"Microsoft Windows [Version 10.0]\r\n\r\n");
    let work = absolute("work");
    world.pty(&shell.prompt(None, 0, &home(), "C:\\home>"));
    assert!(world.hellos().is_empty(), "not before the terminal was quiet after the prompt");
    world.tick(millis(PROMPT_QUIET) - 1);
    assert!(world.hellos().is_empty());
    world.tick(1);
    assert_eq!(world.hellos(), [(KernelLevel::Prompt, path(&home()))]);
    assert_eq!(world.engine.level(), Some(KernelLevel::Prompt));
    assert_eq!(world.lines[&OutputStream::Startup], ["Microsoft Windows [Version 10.0]"]);

    let run = world.submit_text("echo hi");
    assert!(world.started(run));
    assert_eq!(world.typed, ["echo hi\r"]);
    assert_eq!(world.engine.status().run, Some(run));
    world.pty(b"echo hi\r\nhi\r\n\r\n");
    world.pty(&shell.prompt(None, 0, &work, "C:\\work>"));
    assert!(world.finished(run).is_none(), "not before the prompt settled");
    world.quiet();
    assert_eq!(world.finished(run), Some((RunStatus::Unknown, path(&work), false)));
    assert_eq!(world.run_lines(run), ["hi"]);
    assert!(!world.everywhere().iter().any(|line| line.contains("C:\\")), "no prompt anywhere");

    // The echo where the console put it (rows below the cleared screen) and a run with no
    // output of its own.
    let cd = world.submit_text("cd ..");
    world.pty(b"\r\n\r\ncd ..\r\n\r\n");
    world.pty(&shell.prompt(None, 0, &home(), "C:\\home>"));
    world.quiet();
    assert_eq!(world.finished(cd), Some((RunStatus::Unknown, path(&home()), false)));
    assert_eq!(world.run_lines(cd), Vec::<String>::new());

    world.ask(9, "ec");
    assert_eq!(world.answers, [CompletionReply::unavailable(9)], "Prompt level");
}

/// Review round 1 items 1, 7: a cmd prompt with shown text after it is no prompt. A batch file
/// with echo on prints the whole prompt (markers included) before each of its commands, and a
/// program that asks for input shows its question after a prompt printed before it: the run
/// goes on, nothing is typed into the program (the next queued run is submitted only after
/// `run_finished`), the lines stay the run's output, and the directory of such a prompt is not
/// the session's.
#[test]
fn a_cmd_prompt_with_text_after_it_is_no_prompt() {
    let shell = Shell::new(CMD);
    let mut world = shell.ready();
    let forged = absolute("forged");
    let run = world.submit_text("batch.cmd");
    world.pty(b"batch.cmd\r\n\r\n");
    world.pty(&shell.prompt(None, 0, &forged, "C:\\forged>"));
    world.pty(b"echo one\r\none\r\n\r\n");
    world.pty(&shell.prompt(None, 0, &forged, "C:\\forged>"));
    world.pty(b"set /p ck=ck-question ");
    world.tick(5_000);
    assert!(world.finished(run).is_none(), "the run goes on");
    assert_eq!(world.typed.len(), 1, "nothing is typed into the program");
    world.input(run, InputEvent::Text("y".into()));
    world.pty(b"y\r\n\r\n");
    world.pty(&shell.prompt(None, 0, &home(), "C:\\home>"));
    world.quiet();
    assert_eq!(world.finished(run), Some((RunStatus::Unknown, path(&home()), false)));
    let lines = world.run_lines(run);
    for shown in ["C:\\forged>echo one", "one", "ck-question"] {
        assert!(lines.iter().any(|line| line.contains(shown)), "{shown} in {lines:?}");
    }
    assert!(world.background().is_empty(), "{:?}", world.background());

    // The same for a file printed with `type`: a prompt in it, then the rest of the file.
    let typed = world.submit_text("type forged.txt");
    world.pty(b"type forged.txt\r\n");
    world.pty(&shell.prompt(None, 0, &forged, "C:\\forged>"));
    world.pty(b"after\r\n\r\n");
    world.pty(&shell.prompt(None, 0, &home(), "C:\\home>"));
    world.quiet();
    assert_eq!(world.finished(typed), Some((RunStatus::Unknown, path(&home()), false)));
    assert!(world.run_lines(typed).iter().any(|line| line.contains("after")));
}

/// Review round 1 item 1: bash's and PowerShell's markers carry the session's nonce, learned
/// from the first prompt; a marker without it, or with another one (a file printed by `cat`,
/// a program), is no boundary, whatever follows it. The run ends at the shell's real prompt
/// with its status and directory.
#[test]
fn markers_without_the_sessions_nonce_are_no_boundary() {
    let shell = Shell::new(BASH);
    let mut world = shell.ready();
    let forged = absolute("forged");
    let other = Token::generate().expect("a token");
    let run = world.submit_text("cat forged.txt; read ck");
    world.pty(b"cat forged.txt; read ck\r\n");
    world.pty(&shell.execute());
    world.pty(b"before\r\n");
    world.pty(&prompt_with(Some(0), 0, &forged, "fake$ ", None));
    world.pty(&prompt_with(Some(0), 0, &forged, "other$ ", Some(&other)));
    world.pty(&Marker::Execute { nonce: None }.encode());
    world.tick(5_000);
    assert!(world.finished(run).is_none(), "the run goes on");
    assert_eq!(world.typed.len(), 1, "nothing is typed into `read`");
    world.input(run, InputEvent::Text("y".into()));
    world.pty(b"y\r\n");
    world.pty(&shell.prompt(Some(0), 0, &home(), "$ "));
    assert_eq!(world.finished(run), Some((RunStatus::Succeeded, path(&home()), false)));
    let lines = world.run_lines(run);
    assert_eq!(lines.first().map(String::as_str), Some("before"), "{lines:?}");
    assert!(lines.iter().any(|line| line.contains("fake$")), "{lines:?}");
}

/// Git Bash at Prompt level: bracketed paste (the shell turned it on before its prompt) types a
/// multi-line text as one paste and Enter, once the terminal has been quiet after the prompt;
/// the echo up to the execute marker is not output; the status is `$?` from the next prompt
/// marker, whose type-ahead count goes into the next run's start.
#[test]
fn bash_runs_are_pasted_and_their_output_starts_at_the_execute_marker() {
    let shell = Shell::new(BASH);
    let mut world = prompt_world(BASH);
    world.launch(KernelLevel::Full);
    world.pty(b"\x1b[?2004h");
    world.pty(&shell.prompt(Some(0), 0, &home(), "$ "));
    assert!(world.hellos().is_empty(), "the first prompt counts once it has settled");
    world.quiet();
    assert_eq!(world.hellos().first().map(|h| h.0), Some(KernelLevel::Prompt));

    let run = world.submit_text("echo a\necho b\n");
    assert_eq!(world.typed, ["\x1b[200~echo a\recho b\x1b[201~\r"]);
    world.pty(b"\x1b[?2004l\r\necho a\r\necho b\r\n");
    world.pty(&shell.execute());
    world.pty(b"a\r\nb\r\n");
    // A second execute marker (the paste's second command) is nothing.
    world.pty(&shell.execute());
    world.pty(b"\x1b[?2004h");
    world.pty(&shell.prompt(Some(0), 4, &home(), "$ "));
    assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Succeeded));
    assert_eq!(world.run_lines(run), ["a", "b"]);

    let failed = world.submit_text("false");
    assert_eq!(world.typed.len(), 1, "not before the terminal was quiet after the prompt");
    world.quiet();
    assert_eq!(world.type_ahead(failed), Some(4), "dropped at the prompt before it");
    world.pty(b"false\r\n");
    world.pty(&shell.execute());
    world.pty(&shell.prompt(Some(1), 0, &home(), "$ "));
    assert_eq!(world.finished(failed).map(|f| f.0), Some(RunStatus::Failed(1)));
    assert_eq!(world.type_ahead(failed), Some(4));
}

/// fish draws its prompt between the markers and then moves its cursor back over the row
/// (K.md "fish at Prompt level": erase to the end of the row, a carriage return, the cursor
/// forward). That shows nothing after the prompt: the first prompt settles and counts, a run
/// ends at the next one, and neither prompt nor echo is output.
#[test]
fn a_carriage_return_after_the_input_marker_shows_nothing_after_the_prompt() {
    const BACK: &[u8] = b"\x1b[K\r\x1b[11C";
    let shell = Shell::new(BASH);
    let mut world = prompt_world(BASH);
    world.launch(KernelLevel::Prompt);
    world.pty(b"\x1b[?2004h");
    world.pty(&shell.prompt(Some(0), 0, &home(), "ck-prompt> "));
    world.pty(BACK);
    world.quiet();
    assert_eq!(world.hellos().first().map(|h| h.0), Some(KernelLevel::Prompt));
    let run = world.submit_text("echo m05");
    world.pty(b"\rck-prompt> echo m05\r\n");
    world.pty(&shell.execute());
    world.pty(b"m05\r\n");
    world.pty(&shell.prompt(Some(0), 0, &home(), "ck-prompt> "));
    world.pty(BACK);
    assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Succeeded));
    assert_eq!(world.run_lines(run), ["m05"]);
    assert!(!world.everywhere().iter().any(|line| line.contains("ck-prompt>")));
    // A carriage return before other text is text after the prompt as before: the next run
    // waits for the terminal to be quiet again.
    world.pty(b"\rck-background\r\n");
    let next = world.submit_text("echo next");
    assert!(!world.started(next), "not before the terminal was quiet after the text");
    world.quiet();
    assert!(world.started(next));
}

/// A run ends with its prompt, not with the daemon's next message. A read that holds the run's
/// last line and the prompt after it stops at the line's message until that is sent; the input
/// marker behind it, which ends the run, is taken at the next tick, which the engine asks for at
/// once (the session host sends, then sleeps until [`Engine::next_deadline`]). Through a daemon
/// that acknowledges output at its next flush, a fish run ended a second late (M3-05).
#[test]
fn a_prompt_read_with_the_run_s_last_line_ends_the_run_at_once() {
    let shell = Shell::new(BASH);
    let mut world = shell.ready();
    let run = world.submit_text("echo m05");
    let mut read = b"echo m05\r\n".to_vec();
    read.extend(shell.execute());
    read.extend(b"m05\r\n");
    read.extend(shell.prompt(Some(0), 0, &home(), "$ "));
    // As the session host's turn: the read, a tick, then what is due goes out; the daemon says
    // nothing meanwhile.
    let now = Duration::from_millis(world.now);
    let at = world.at();
    assert_eq!(world.engine.pty_output(&read, at), read.len());
    world.engine.tick(now);
    while let Some(frame) = world.engine.poll_message() {
        world.take(&frame);
    }
    assert_eq!(world.finished(run), None, "the input marker waits behind the line's message");
    let next = world.engine.next_deadline();
    assert!(next.is_some_and(|deadline| deadline <= now), "the next tick is due at once: {next:?}");
    world.engine.tick(now);
    while let Some(frame) = world.engine.poll_message() {
        world.take(&frame);
    }
    assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Succeeded));
    assert_eq!(world.run_lines(run), ["m05"]);
}

/// Review round 1 items 1(c), 3: a bash line that never executes (a syntax error, a failed
/// history expansion) has no execute marker. Its run ends `Unknown` at the next prompt, whatever
/// status that prompt says, and only the echo is dropped: the error is the run's output.
#[test]
fn a_bash_line_without_its_execute_marker_ends_unknown_and_keeps_its_errors() {
    let shell = Shell::new(BASH);
    let mut world = shell.ready();
    let run = world.submit_text("if then");
    world.pty(b"if then\r\nbash: syntax error near unexpected token `then'\r\n");
    world.pty(&shell.prompt(Some(2), 0, &home(), "$ "));
    assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Unknown));
    assert_eq!(world.run_lines(run), ["bash: syntax error near unexpected token `then'"]);
}

/// Review round 1 item 1(c): a cmd or PowerShell run whose echo never came ends `Unknown` once
/// the shell sits quiet at its prompt, whatever status the prompt says; what the shell showed
/// meanwhile is not the run's.
#[test]
fn a_run_without_its_echo_ends_unknown() {
    let shell = Shell::new(PS);
    let mut world = shell.ready();
    let run = world.submit_text("Write-Output hi");
    world.pty(b"something else\r\n");
    world.pty(&shell.prompt(Some(0), 0, &home(), "PS> "));
    assert!(world.finished(run).is_none(), "the echo may still come");
    world.quiet();
    assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Unknown));
    assert!(world.run_lines(run).is_empty());
    assert!(world.background().contains(&"something else".to_owned()));
}

/// Review round 1 item 2: a line typed ahead into a program runs before a queued run, and
/// shifts no run's output. cmd reads it right after the prompt (so that prompt never settles:
/// the line is part of the run it was typed into); a PowerShell that got it after the next run
/// was typed runs it first, and the run's output starts at its own echo.
#[test]
fn type_ahead_shifts_no_runs_output() {
    let shell = Shell::new(CMD);
    let mut world = shell.ready();
    let first = world.submit_text("timeout 5");
    world.pty(b"timeout 5\r\nWaiting\r\n");
    world.input(first, InputEvent::Text("echo ahead".into()));
    world.pty(&shell.prompt(None, 0, &home(), "C:\\>"));
    world.pty(b"echo ahead\r\nahead\r\n\r\n");
    world.pty(&shell.prompt(None, 0, &home(), "C:\\>"));
    world.quiet();
    assert_eq!(world.finished(first).map(|f| f.0), Some(RunStatus::Unknown));
    assert!(world.run_lines(first).contains(&"ahead".to_owned()), "{:?}", world.run_lines(first));
    let second = world.submit_text("echo two");
    world.pty(b"echo two\r\ntwo\r\n\r\n");
    world.pty(&shell.prompt(None, 0, &home(), "C:\\>"));
    world.quiet();
    assert_eq!(world.run_lines(second), ["two"]);

    let shell = Shell::new(PS);
    let mut world = shell.ready();
    let run = world.submit_text("echo two");
    world.pty(b"PS> echo ahead\r\nahead\r\n");
    world.pty(&shell.prompt(Some(0), 0, &home(), "PS> "));
    world.pty(b"echo two\r\ntwo\r\n");
    world.pty(&shell.prompt(Some(5), 0, &home(), "PS> "));
    assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Failed(5)));
    assert_eq!(world.run_lines(run), ["two"]);
    assert!(world.background().contains(&"ahead".to_owned()), "{:?}", world.background());
}

/// A cmd or PowerShell run whose program waits for input, with the run's echo still on the
/// screen, keeps its output however long it waits: no background burst ends there.
#[test]
fn a_run_that_waits_before_its_echo_is_seen_keeps_its_output() {
    let shell = Shell::new(PS);
    let mut world = shell.ready();
    let run = world.submit_text("Read-Host");
    world.pty(b"Read-Host\r\nck-question ");
    world.tick(5_000);
    world.pty(b"y\r\nck-after\r\n");
    world.pty(&shell.prompt(Some(0), 0, &home(), "PS> "));
    assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Succeeded));
    assert_eq!(world.run_lines(run), ["ck-question y", "ck-after"]);
    assert!(world.background().is_empty(), "{:?}", world.background());
}

/// A shell without bracketed paste (cmd) gets multi-line text one line at a time, each at its
/// next prompt, as a user types it; the run ends at the prompt after its last line, and its
/// output is the output of each line without the prompts and echoes between them.
#[test]
fn without_bracketed_paste_lines_are_typed_one_at_a_time() {
    let shell = Shell::new(CMD);
    let mut world = shell.ready();
    let run = world.submit_text("echo a\r\necho b");
    assert_eq!(world.typed, ["echo a\r"]);
    world.pty(b"echo a\r\na\r\n\r\n");
    world.pty(&shell.prompt(None, 0, &home(), "C:\\>"));
    assert_eq!(world.typed.len(), 1, "not before the prompt settled");
    world.quiet();
    assert_eq!(world.typed, ["echo a\r", "echo b\r"]);
    assert!(world.finished(run).is_none());
    world.pty(b"echo b\r\nb\r\n\r\n");
    world.pty(&shell.prompt(None, 0, &home(), "C:\\>"));
    world.quiet();
    assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Unknown));
    assert_eq!(world.run_lines(run), ["a", "b"]);
}

/// Review round 1 item 5: text the shell continues (cmd's `More? `, PowerShell's `>> `) gets
/// its next line once the continuation prompt is the last thing shown and the terminal is
/// quiet; the continuation prompts and echoes are not output.
#[test]
fn continued_lines_are_typed_at_the_continuation_prompt() {
    for (markers, continued) in [(CMD, "More? "), (PS, ">> ")] {
        let shell = Shell::new(markers);
        let mut world = shell.ready();
        let run = world.submit_text("if exist x (\necho y\n)");
        assert_eq!(world.typed, ["if exist x (\r"]);
        world.pty(format!("if exist x (\r\n{continued}").as_bytes());
        assert_eq!(world.typed.len(), 1, "not before the terminal is quiet");
        world.quiet();
        assert_eq!(world.typed, ["if exist x (\r", "echo y\r"]);
        world.pty(format!("echo y\r\n{continued}").as_bytes());
        world.quiet();
        assert_eq!(world.typed.last().map(String::as_str), Some(")\r"));
        world.pty(b")\r\ny\r\n\r\n");
        world.pty(&shell.prompt(markers.nonce.then_some(0), 0, &home(), "C:\\>"));
        world.quiet();
        let status = if markers.nonce { RunStatus::Succeeded } else { RunStatus::Unknown };
        assert_eq!(world.finished(run).map(|f| f.0), Some(status));
        assert_eq!(world.run_lines(run), ["y"], "{markers:?}");
    }

    // Text after the continuation prompt (a program the first line started, asking): no
    // typing until the continuation prompt is the last thing shown again.
    let shell = Shell::new(CMD);
    let mut world = shell.ready();
    world.submit_text("if exist x (\necho y\n)");
    world.pty(b"if exist x (\r\nMore? Password: ");
    world.quiet();
    world.tick(5_000);
    assert_eq!(world.typed.len(), 1);
}

/// Spec §4.5 rule 2, Scenario G: what a background program prints while the shell sits at its
/// prompt is background output, in a burst of its own; the run that started it ended at once.
#[test]
fn output_at_the_prompt_is_background_output() {
    let shell = Shell::new(BASH);
    let mut world = shell.ready();
    let run = world.submit_text("(sleep 2; echo done) &");
    world.pty(b"(sleep 2; echo done) &\r\n");
    world.pty(&shell.execute());
    world.pty(b"[1] 1234\r\n");
    world.pty(&shell.prompt(Some(0), 0, &home(), "$ "));
    assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Succeeded));
    world.pty(b"done\r\n");
    world.tick(2_100);
    assert_eq!(world.background(), ["done"]);
    assert_eq!(world.run_lines(run), ["[1] 1234"]);

    // Output after a bash prompt starts its quiet wait again: the next run is typed after it.
    let next = world.submit_text("true");
    assert_eq!(world.typed.len(), 2, "typed at once: the prompt was quiet");
    assert!(world.started(next));
}

/// Review round 1 item 4: the rows of a prompt (from its prompt marker to its input marker) are
/// not output, a two-line prompt's too; but what the terminal shows after a prompt marker whose
/// input marker does not follow within [`PROMPT_DRAW_LIMIT`] is output after all.
#[test]
fn only_a_prompts_own_rows_are_dropped() {
    let shell = Shell::new(BASH);
    let mut world = shell.ready();
    world.pty(&shell.prompt(Some(0), 0, &home(), "user@host MINGW64 ~\r\n$ "));
    world.tick(3_000);
    assert!(!world.everywhere().iter().any(|line| line.contains("user@host")));

    let marker = Marker::Prompt { exit: Some(0), discarded: 0, nonce: shell.nonce.clone() };
    world.pty(&marker.encode());
    world.pty(b"line one\r\nline two\r\n");
    world.tick(millis(PROMPT_DRAW_LIMIT) - 1);
    assert!(world.background().is_empty(), "held while the prompt may still be drawn");
    world.tick(1);
    assert_eq!(world.background(), ["line one", "line two"]);
    world.pty(&Marker::Input { nonce: shell.nonce.clone() }.encode());
    let run = world.submit_text("true");
    world.quiet();
    assert!(world.started(run), "the late input marker still makes a prompt");
}

/// Spec §4.4 item 5, §6.7: an interrupt of a typed run is Ctrl-C, and the host decides that the
/// run was `Interrupted`, whatever status the next prompt says; a run that waits for the prompt
/// is withdrawn (never typed, `Interrupted` without starting). Live input that came before the
/// run was typed is written after its text.
#[test]
fn interrupts_and_input_at_prompt_level() {
    let shell = Shell::new(CMD);
    let mut world = shell.ready();
    let run = world.submit_text("ping -t localhost");
    world.pty(b"ping -t localhost\r\nReply\r\n");
    world.send(&HostCommand::Interrupt(run));
    assert_eq!(world.interrupts, 1);
    world.pty(b"^C\r\n");
    world.pty(&shell.prompt(None, 0, &home(), "C:\\>"));
    world.quiet();
    assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Interrupted));

    // A prompt being drawn holds the next run until it counts.
    world.pty(&Marker::Prompt { exit: None, discarded: 0, nonce: None }.encode());
    let waiting = world.submit_text("echo never");
    world.input(waiting, InputEvent::Text("y".into()));
    assert_eq!(world.typed.len(), 1, "not typed before the prompt is drawn");
    world.send(&HostCommand::Interrupt(waiting));
    assert_eq!(world.interrupts, 1, "nothing to interrupt in the shell");
    assert_eq!(world.finished(waiting).map(|f| f.0), Some(RunStatus::Interrupted));
    assert!(!world.started(waiting));
    world.pty(&Marker::Input { nonce: None }.encode());
    world.quiet();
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

/// Spec §4.5 rule 3: a kernel that exits during a run ends it `Interrupted`.
#[test]
fn the_kernels_exit_ends_a_typed_run_interrupted() {
    let shell = Shell::new(CMD);
    let mut world = shell.ready();
    let run = world.submit_text("exit 3");
    world.pty(b"exit 3\r\n");
    world.engine.kernel_exited(KernelExit::Code(3), world.at());
    world.engine.pty_closed(world.at());
    world.pump();
    assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Interrupted));
    assert!(world.engine.is_done());
}

/// Spec §4.2: a shell that shows no prompt in time (with a fallback run) continues at Raw level
/// as that run; without one the host waits for the prompt.
#[test]
fn no_prompt_in_time_falls_back_to_raw_level() {
    let shell = Shell::new(CMD);
    let mut world = prompt_world(CMD);
    world.engine.set_hello_timeout(Duration::from_secs(1));
    world.launch(KernelLevel::Prompt);
    world.pty(b"More? ");
    world.tick(0);
    world.tick(1_100);
    assert_eq!(world.hellos(), [(KernelLevel::Raw, path(&absolute("start")))]);
    assert!(world.started(world.fallback));
    // Its prompt markers later make nothing.
    world.pty(&shell.prompt(None, 0, &home(), "C:\\>"));
    world.quiet();
    assert_eq!(world.hellos().len(), 1);
}

/// Spec §4.2, brief item 5, review round 1 item 6: a Full-level PowerShell kernel that does not
/// start continues at Prompt level through its prompt markers once the host gave up on it
/// (the hello timeout, or its channel ended): the channel is closed and the session waits for the
/// shell's first prompt. A prompt the shell marked while its kernel was starting does not end
/// that wait (a profile can print one); it is taken once the session is at Prompt level.
#[test]
fn a_full_kernel_that_does_not_start_continues_at_prompt_level() {
    let driver = Driver { channel: true, rebind: false, prompt: Some(PS) };
    let shell = Shell::new(PS);
    let mut world = World::new(driver);
    world.engine.set_hello_timeout(Duration::from_secs(1));
    world.launch(KernelLevel::Full);
    world.pty(b"loading profile\r\n");
    world.tick(0);
    world.tick(1_100);
    assert!(world.closed, "the channel is closed");
    assert!(world.hellos().is_empty(), "the level is the one achieved");
    world.pty(&shell.prompt(Some(0), 0, &home(), "PS> "));
    world.quiet();
    assert_eq!(world.hellos(), [(KernelLevel::Prompt, path(&home()))]);
    let run = world.submit_text("Write-Output hi");
    world.pty(b"Write-Output hi\r\nhi\r\n");
    world.pty(&shell.prompt(Some(3), 0, &home(), "PS> "));
    assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Failed(3)));
    assert_eq!(world.run_lines(run), ["hi"]);
    assert_eq!(world.lines[&OutputStream::Startup], ["loading profile"]);

    // A prompt while the kernel starts: nothing changes, and the kernel comes up at Full level.
    let mut world = World::new(driver);
    world.launch(KernelLevel::Full);
    world.pty(&shell.prompt(Some(0), 0, &home(), "PS> "));
    world.tick(5_000);
    assert!(!world.closed, "a prompt marker does not end the kernel's start");
    assert!(world.hellos().is_empty());
    let token = world.init();
    world.pty(&Marker::Hello { token }.encode());
    world.line(&hello(Some(4242)));
    world.line(&ShellMessage::Ready { cwd: home() });
    assert_eq!(world.engine.level(), Some(KernelLevel::Full));

    // ... and when the kernel does not come up, that prompt is the first at Prompt level (its
    // directory, reported while the kernel was starting, is not taken: the launch's stays).
    let mut world = World::new(driver);
    world.engine.set_hello_timeout(Duration::from_secs(1));
    world.launch(KernelLevel::Full);
    world.pty(&shell.prompt(Some(0), 0, &home(), "PS> "));
    world.tick(0);
    world.tick(1_100);
    assert!(world.closed);
    world.quiet();
    assert_eq!(world.hellos(), [(KernelLevel::Prompt, path(&absolute("start")))]);
    let run = world.submit_text("Write-Output hi");
    assert!(world.started(run));

    // ... but not when the profile showed text after it (it asks something): the prompt is
    // forgotten, and with no other prompt the session falls back to Raw level.
    let mut world = World::new(driver);
    world.engine.set_hello_timeout(Duration::from_secs(1));
    world.launch(KernelLevel::Full);
    world.pty(&prompt_with(Some(0), 0, &home(), "PS> ", Some(&Token::generate().unwrap())));
    world.pty(b"ck-pass: ");
    world.tick(0);
    world.tick(1_100);
    world.quiet();
    assert!(world.hellos().is_empty(), "{:?}", world.hellos());
    world.tick(0);
    world.tick(1_100);
    assert_eq!(world.hellos(), [(KernelLevel::Raw, path(&absolute("start")))]);
    assert!(world.typed.is_empty());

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

/// The quiet gate looks at shown text only: the console host's own sequences (its cursor
/// position query, cursor moves) after a cmd prompt do not keep it from settling.
#[test]
fn the_console_hosts_sequences_are_not_shown_text() {
    let shell = Shell::new(CMD);
    let mut world = prompt_world(CMD);
    world.launch(KernelLevel::Prompt);
    world.pty(&shell.prompt(None, 0, &home(), "C:\\>"));
    world.pty(b"\x1b[6n\x1b[?25h\x1b[1;5H");
    world.quiet();
    assert_eq!(world.hellos().len(), 1);
}

/// Review round 2 item 1: the session's nonce is learned only from a prompt that settles (its
/// input marker is the last shown text, then the terminal is quiet), never from start-up output
/// that merely looks like a prompt: a forged prompt followed by a question (`read -s -p`,
/// `Read-Host -AsSecureString`) teaches nothing, a forged prompt marker alone is replaced by the
/// next one, and the shell's own prompt then counts. A nonce from start-up output is no
/// boundary later.
#[test]
fn the_nonce_is_learned_only_from_a_prompt_that_settles() {
    let shell = Shell::new(BASH);
    let forged = Token::generate().expect("a token");
    let mut world = prompt_world(BASH);
    world.launch(KernelLevel::Prompt);
    world.pty(&prompt_with(Some(0), 0, &absolute("forged"), "fake$ ", Some(&forged)));
    world.pty(b"ck-pass: ");
    world.quiet();
    world.tick(5_000);
    assert!(world.hellos().is_empty(), "a prompt with text after it teaches nothing");
    // A prompt marker alone, then the shell's own prompt.
    world.pty(b"\r\n");
    world
        .pty(&Marker::Prompt { exit: Some(0), discarded: 0, nonce: Some(forged.clone()) }.encode());
    world.pty(b"more start-up output\r\n");
    world.pty(&shell.prompt(Some(0), 0, &home(), "$ "));
    world.quiet();
    assert_eq!(world.hellos(), [(KernelLevel::Prompt, path(&home()))]);
    assert!(world.lines[&OutputStream::Startup].iter().any(|l| l.contains("ck-pass:")));

    let run = world.submit_text("cat forged.txt");
    world.pty(b"cat forged.txt\r\n");
    world.pty(&shell.execute());
    world.pty(&prompt_with(Some(0), 0, &absolute("forged"), "fake$ ", Some(&forged)));
    world.pty(b"\r\nafter\r\n");
    assert!(world.finished(run).is_none(), "the start-up output's nonce is no boundary");
    world.pty(&shell.prompt(Some(0), 0, &home(), "$ "));
    assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Succeeded));

    // The wait for the first prompt goes on until one counts: Raw level, nothing typed.
    let mut world = prompt_world(BASH);
    world.engine.set_hello_timeout(Duration::from_secs(1));
    world.launch(KernelLevel::Prompt);
    world.pty(&prompt_with(Some(0), 0, &home(), "fake$ ", Some(&forged)));
    world.pty(b"ck-pass: ");
    world.tick(0);
    world.tick(1_100);
    assert_eq!(world.hellos(), [(KernelLevel::Raw, path(&absolute("start")))]);
    assert!(world.typed.is_empty());
}

/// Review round 2 item 5: a cmd prompt whose own text is shown again (the console host repaints
/// it, after a resize) still settles, and still lets a run be typed; other text after it does
/// not.
#[test]
fn a_repainted_cmd_prompt_still_counts() {
    let shell = Shell::new(CMD);
    let mut world = prompt_world(CMD);
    world.launch(KernelLevel::Prompt);
    world.pty(&shell.prompt(None, 0, &home(), "C:\\home>"));
    world.pty(b"\x1b[1;1HC:\\home>");
    world.quiet();
    assert_eq!(world.hellos().len(), 1, "the repainted prompt settled");

    world.pty(b"\x1b[5;1HC:\\home>\x1b[5;9H");
    let run = world.submit_text("echo one");
    assert!(world.typed.is_empty(), "not before the terminal was quiet again");
    world.quiet();
    assert_eq!(world.typed, ["echo one\r"]);
    world.pty(b"echo one\r\none\r\n\r\n");
    world.pty(&shell.prompt(None, 0, &home(), "C:\\home>"));
    world.quiet();
    assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Unknown));

    world.pty(b"bg\r\n");
    let held = world.submit_text("echo two");
    world.tick(5_000);
    assert_eq!(world.typed.len(), 1, "text after a cmd prompt: no typing");
    assert!(!world.started(held));
}

/// Review round 2 item 2: an echo that PSReadLine padded with blanks to the margin (it does
/// when the line before was longer) wraps into the run's first output row, so the two arrive as
/// one wrapped line: the echo is found, and the rest of the line is the run's output.
#[test]
fn an_echo_padded_to_the_margin_is_split_from_the_output() {
    let shell = Shell::new(PS);
    let mut world = shell.ready();
    let run = world.submit_text("Write-Output 'ck-x'");
    // The row: the prompt's last line (`$ `, see `Shell::ready`), the echo, blanks.
    let echo = "$ Write-Output 'ck-x'";
    let pad = " ".repeat(80 - echo.len());
    world.pty(format!("{echo}{pad}ck-x\r\n").as_bytes());
    world.pty(&shell.prompt(Some(0), 0, &home(), "PS> "));
    assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Succeeded));
    assert_eq!(world.run_lines(run), ["ck-x"]);
    assert!(world.background().is_empty(), "{:?}", world.background());

    // Review round 3 item 2: only an echo at the start of its row or right after the prompt
    // counts; other text before it is not the shell's echo.
    let other = world.submit_text("Write-Output 'ck-z'");
    world.quiet();
    let row = "xx Write-Output 'ck-z'";
    let pad = " ".repeat(80 - row.len());
    world.pty(format!("{row}{pad}ck-z\r\n").as_bytes());
    world.pty(&shell.prompt(Some(0), 0, &home(), "PS> "));
    world.quiet();
    assert_eq!(world.finished(other).map(|f| f.0), Some(RunStatus::Unknown));
    assert!(world.run_lines(other).is_empty());

    // A long typed line, wrapped by the terminal, is one line: its echo is found too.
    let long = format!("Write-Output 'ck-{}'", "y".repeat(120));
    let wide = world.submit_text(&long);
    world.quiet();
    world.pty(format!("PS> {long}\r\nck-{}\r\n", "y".repeat(120)).as_bytes());
    world.pty(&shell.prompt(Some(0), 0, &home(), "PS> "));
    assert_eq!(world.run_lines(wide), [format!("ck-{}", "y".repeat(120))]);
}

/// Review round 3 item 1: a nonce learned from a forged first prompt (start-up output that
/// looked like a prompt, then a silent step) is learned again from the shell's own prompt when
/// a typed run is never shown taken (no execute marker with the learned nonce) and a prompt
/// with another nonce settles; the run ends `Unknown`, and the session goes on with the shell's
/// nonce. A run the shell took is not ended by such a prompt (a program can print one).
#[test]
fn a_forged_first_prompt_is_unlearned_at_the_shells_own() {
    let shell = Shell::new(BASH);
    let forged = Token::generate().expect("a token");
    let mut world = prompt_world(BASH);
    world.launch(KernelLevel::Prompt);
    world.pty(&prompt_with(Some(0), 0, &absolute("forged"), "fake$ ", Some(&forged)));
    world.quiet();
    assert_eq!(world.hellos().len(), 1, "a silent step after it: it settled");
    // The shell's own prompt, while idle: another nonce, no boundary.
    world.pty(b"\r\n");
    world.pty(&shell.prompt(Some(0), 0, &home(), "$ "));
    world.quiet();
    let run = world.submit_text("echo hi");
    assert_eq!(world.typed.len(), 1);
    world.pty(b"echo hi\r\n");
    world.pty(&shell.execute());
    world.pty(b"hi\r\n");
    world.pty(&shell.prompt(Some(0), 0, &home(), "$ "));
    assert!(world.finished(run).is_none(), "not before it settled");
    world.quiet();
    assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Unknown));
    assert_eq!(world.run_lines(run), ["hi"]);

    let next = world.submit_text("true");
    assert!(world.started(next), "typed at once: that prompt settled");
    world.pty(b"true\r\n");
    world.pty(&shell.execute());
    world.pty(&shell.prompt(Some(0), 0, &home(), "$ "));
    assert_eq!(world.finished(next).map(|f| f.0), Some(RunStatus::Succeeded));

    let taken = world.submit_text("cat forged.txt");
    world.quiet();
    world.pty(b"cat forged.txt\r\n");
    world.pty(&shell.execute());
    world.pty(&prompt_with(Some(0), 0, &absolute("forged"), "fake$ ", Some(&forged)));
    world.quiet();
    world.tick(5_000);
    assert!(world.finished(taken).is_none(), "a run the shell took goes on");
    world.pty(b"\r\n");
    world.pty(&shell.prompt(Some(0), 0, &home(), "$ "));
    assert_eq!(world.finished(taken).map(|f| f.0), Some(RunStatus::Succeeded));
}

/// Review round 3 item 4: a launch without a fallback run (a 1.0 daemon) whose Full-level
/// kernel did not start waits for the shell's prompt only for the hello timeout too; then the
/// session stays without a level, as a Full-level start without a fallback does.
#[test]
fn without_a_fallback_run_the_wait_for_a_prompt_after_a_full_start_ends_too() {
    let driver = Driver { channel: true, rebind: false, prompt: Some(PS) };
    let shell = Shell::new(PS);
    let mut world = World::new(driver);
    world.engine.set_hello_timeout(Duration::from_secs(1));
    let launch = LaunchSpec {
        env: ExecEnv::Host,
        program: absolute("pwsh"),
        args: Vec::new(),
        cwd: Some(EnvPath::Host(absolute("start").into())),
        env_overrides: Vec::new(),
        level: KernelLevel::Full,
    };
    let size = TerminalSize::new(80, 24).unwrap();
    world.send(&HostCommand::Launch { launch, size, raw_run: None });
    world.pty(&shell.prompt(Some(0), 0, &home(), "PS> "));
    world.pty(b"ck-pass: ");
    world.tick(0);
    world.tick(1_100);
    assert!(world.closed, "the Full-level start was given up");
    world.tick(0);
    world.tick(1_100);
    assert!(world.hellos().is_empty());
    world.pty(&shell.prompt(Some(0), 0, &home(), "PS> "));
    world.quiet();
    assert!(world.hellos().is_empty(), "no level: a later prompt makes nothing");
    assert_eq!(world.engine.level(), None);
}

/// Review rounds 3 and 4: a Ctrl-C key typed into a run at Prompt level ends it `Interrupted`
/// when its status says a Ctrl-C ended it, or, for cmd (no status), when its prompt came
/// within a second of that key with no other key after it; otherwise the status stands.
#[test]
fn a_ctrl_c_key_typed_at_prompt_level_ends_the_run_interrupted_when_a_ctrl_c_ended_it() {
    let shell = Shell::new(PS);
    let mut world = shell.ready();
    let run = world.submit_text("ping -t localhost");
    world.pty(b"ping -t localhost\r\nReply\r\n");
    world.input(run, ctrl_c());
    assert_eq!(world.interrupts, 0, "a key, not the host's interrupt");
    assert!(world.written.ends_with(&[0x03]));
    world.pty(b"^C\r\n");
    world.pty(&shell.prompt(Some(-1_073_741_510), 0, &home(), "PS> "));
    assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Interrupted));
    world.quiet();
    let repl = world.submit_text("python");
    world.pty(b"python\r\n>>> ");
    world.input(repl, ctrl_c());
    world.pty(b"\r\nKeyboardInterrupt\r\n>>> ");
    world.input(repl, InputEvent::Text("exit()".into()));
    world.pty(b"exit()\r\n");
    world.pty(&shell.prompt(Some(0), 0, &home(), "PS> "));
    assert_eq!(world.finished(repl).map(|f| f.0), Some(RunStatus::Succeeded));

    let cmd = Shell::new(CMD);
    let mut world = cmd.ready();
    let ended = |world: &mut World, after: &[InputEvent], wait: u64| {
        let run = world.submit_text("ping -t localhost");
        world.pty(b"ping -t localhost\r\nReply\r\n");
        world.input(run, ctrl_c());
        for event in after {
            world.input(run, event.clone());
        }
        // The driver ticks right after it hands over input: the key's time.
        world.tick(0);
        world.tick(wait);
        world.pty(b"^C\r\n");
        world.pty(&cmd.prompt(None, 0, &home(), "C:\\>"));
        world.quiet();
        world.finished(run).map(|f| f.0)
    };
    assert_eq!(ended(&mut world, &[], 0), Some(RunStatus::Interrupted));
    let key = InputEvent::Text("y".into());
    assert_eq!(ended(&mut world, &[key], 0), Some(RunStatus::Unknown), "another key after it");
    assert_eq!(ended(&mut world, &[], 1_500), Some(RunStatus::Unknown), "long after it");
}

/// Review round 4 item 2: once the learned nonce is seen again on a later prompt, it is the
/// shell's: a prompt with another nonce never replaces it, also while a typed run was never
/// shown taken.
#[test]
fn a_nonce_seen_again_is_never_learned_again() {
    let shell = Shell::new(BASH);
    let mut world = shell.ready();
    world.pty(&shell.prompt(Some(0), 0, &home(), "$ "));
    world.quiet();
    let run = world.submit_text("ck-run");
    world.pty(b"ck-run\r\noutput\r\n");
    let other = Token::generate().expect("a token");
    world.pty(&prompt_with(Some(0), 0, &absolute("forged"), "fake$ ", Some(&other)));
    world.quiet();
    world.tick(5_000);
    assert!(world.finished(run).is_none(), "the proven nonce stays");
    world.pty(b"\r\n");
    world.pty(&shell.prompt(Some(0), 0, &home(), "$ "));
    assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Unknown), "no execute marker");
}

fn terminal(cols: u16, rows: u16) -> TerminalSize {
    TerminalSize::new(cols, rows).expect("a valid size")
}

/// readline drawing the prompt's last line again, as it does on a resize: return, erase, the
/// line, and its input marker.
fn redraw(shell: &Shell, line: &str) -> Vec<u8> {
    let mut bytes = format!("\r\x1b[K{line}").into_bytes();
    bytes.extend(Marker::Input { nonce: shell.nonce.clone() }.encode());
    bytes
}

/// Spec §4.5 rule 2: the prompt after a run belongs to no cell. bash's input marker with the
/// session's nonce while it sits at its prompt is readline drawing the prompt's last line
/// again (on a resize): that row is no background output, while what a background program
/// printed before it still is, and the next run has exactly its own output.
#[test]
fn a_prompt_bash_draws_again_is_no_background_output() {
    let shell = Shell::new(BASH);
    let mut world = shell.ready();
    let run = world.submit_text("(sleep 1; echo done) &");
    world.pty(b"(sleep 1; echo done) &\r\n");
    world.pty(&shell.execute());
    world.pty(b"[1] 1234\r\n");
    world.pty(&shell.prompt(Some(0), 0, &home(), "user@host MINGW64 ~\r\n$ "));
    assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Succeeded));
    world.pty(&redraw(&shell, "$ "));
    world.tick(2_100);
    assert!(world.background().is_empty(), "{:?}", world.background());
    world.pty(b"done\r\n");
    world.pty(&redraw(&shell, "$ "));
    world.tick(2_100);
    assert_eq!(world.background(), ["done"]);

    let next = world.submit_text("echo ck");
    assert!(world.started(next));
    world.pty(b"echo ck\r\n");
    world.pty(&shell.execute());
    world.pty(b"ck\r\n");
    world.pty(&shell.prompt(Some(0), 0, &home(), "$ "));
    assert_eq!(world.run_lines(next), ["ck"]);
    assert!(!world.everywhere().iter().any(|line| line.trim() == "$"), "{:?}", world.lines);
}

/// readline that handles SIGWINCH between the paste's `ESC` and `[200~` takes the `ESC` alone
/// and types `[200~` into the line (K.md "Prompt level", M2-13). So a resize while bash has not
/// taken a pasted run (no execute marker yet) waits until it has, or until
/// [`RESIZE_HOLD_LIMIT`]; after a resize at the prompt the next paste waits for quiet and comes
/// after a wake. cmd and PowerShell resize at once.
#[test]
fn a_resize_never_meets_a_paste_bash_has_not_taken() {
    let shell = Shell::new(BASH);
    let mut world = shell.ready();
    let run = world.submit_text("echo a");
    assert_eq!(world.typed.len(), 1);
    world.send(&HostCommand::Resize(terminal(60, 20)));
    world.tick(500);
    assert!(world.resizes.is_empty(), "held until bash took the run");
    world.send(&HostCommand::Resize(terminal(70, 20)));
    world.pty(b"echo a\r\n");
    world.pty(&shell.execute());
    assert_eq!(world.resizes, [terminal(70, 20)], "the last size, once bash took the run");
    world.pty(b"a\r\n");
    world.pty(&shell.prompt(Some(0), 0, &home(), "$ "));
    assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Succeeded));
    assert_eq!(world.run_lines(run), ["a"]);

    // At the prompt a resize goes at once, and the next run waits until the terminal has been
    // quiet since (readline's redraw restarts the wait).
    world.quiet();
    world.send(&HostCommand::Resize(terminal(100, 30)));
    assert_eq!(world.resizes.len(), 2);
    let next = world.submit_text("echo b");
    assert_eq!(world.typed.len(), 1, "not right after a resize");
    world.pty(&redraw(&shell, "$ "));
    world.tick(millis(PROMPT_QUIET) - 1);
    assert_eq!(world.typed.len(), 1);
    world.tick(1);
    assert_eq!(world.typed.len(), 2);
    assert!(world.started(next));

    // A resize held for a line bash does not take (it continues it) goes after the limit.
    world.send(&HostCommand::Resize(terminal(80, 24)));
    world.tick(1);
    world.tick(millis(RESIZE_HOLD_LIMIT) - 1);
    assert_eq!(world.resizes.len(), 2);
    world.tick(1);
    assert_eq!(world.resizes.last(), Some(&terminal(80, 24)));

    // readline handles a resize only once it reads typed text: after a resize it is woken with
    // a space and a backspace first (it redraws its prompt then, which is no output), and the
    // paste follows once the terminal is quiet. Without a resize since, a paste goes at once.
    let shell = Shell::new(BASH);
    let mut world = prompt_world(BASH);
    world.launch(KernelLevel::Prompt);
    world.pty(b"\x1b[?2004h");
    world.pty(&shell.prompt(Some(0), 0, &home(), "$ "));
    world.quiet();
    world.send(&HostCommand::Resize(terminal(60, 20)));
    let run = world.submit_text("echo c");
    world.tick(0);
    world.quiet();
    assert_eq!(world.typed, [" \x7f"], "the wake, not the paste");
    assert!(!world.started(run));
    let mut woken = b" \x08 \x08".to_vec();
    woken.extend(redraw(&shell, "$ "));
    world.pty(&woken);
    world.tick(millis(PROMPT_QUIET) - 1);
    assert_eq!(world.typed.len(), 1);
    world.tick(1);
    assert_eq!(world.typed, [" \x7f", "\x1b[200~echo c\x1b[201~\r"]);
    world.pty(b"\x1b[?2004l\r\necho c\r\n");
    world.pty(&shell.execute());
    world.pty(b"c\r\n\x1b[?2004h");
    world.pty(&shell.prompt(Some(0), 0, &home(), "$ "));
    assert_eq!(world.run_lines(run), ["c"]);
    world.tick(2_100);
    assert!(world.background().is_empty(), "{:?}", world.background());
    world.submit_text("echo d");
    assert_eq!(world.typed.len(), 3);
    assert!(world.typed[2].starts_with("\x1b[200~"), "{:?}", world.typed);

    for markers in [CMD, PS] {
        let shell = Shell::new(markers);
        let mut world = shell.ready();
        world.submit_text("ping -n 3 127.0.0.1");
        assert_eq!(world.typed.len(), 1);
        world.send(&HostCommand::Resize(terminal(60, 20)));
        assert_eq!(world.resizes, [terminal(60, 20)], "{markers:?}: at once");
    }
}

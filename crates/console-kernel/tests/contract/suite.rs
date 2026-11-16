//! The kernel contract suite (spec §15.1 "Kernel contract tests", §4.4 items 1–9): the same
//! tests for every shell. Each function takes the shell found on this machine and the
//! pseudoterminal backend; `main.rs` instantiates them per shell.

use std::path::Path;
use std::time::{Duration, Instant};

use console_kernel::{Completeness, HostMessage, ShellKind, ShellMessage};
use console_pty::PtyBackend;

use crate::dialect::Dialect;
use crate::harness::{
    Finished, Home, Kernel, Options, Shell, TIMEOUT, printable, visible, windows,
};

fn hermetic(shell: &Shell, backend: &PtyBackend) -> Kernel {
    let dialect = Dialect(shell.kind);
    Kernel::start(
        shell,
        backend,
        &Options { setup: &move |home| dialect.write_startup_file(home), ..Options::default() },
    )
}

fn assert_contains(run: &Finished, needle: &str) {
    let text = run.text();
    assert!(
        text.contains(needle),
        "{needle:?} not in the run's output: {:?}",
        printable(&run.output)
    );
}

/// Spec §4.4 item 7 and §4.1: the user's startup files load normally, before the kernel loop;
/// what they print is start-up output (before the hello marker), never part of a run; what
/// they define is there for the runs.
pub fn startup_output_and_profiles(shell: &Shell, backend: &PtyBackend) {
    let mut kernel = hermetic(shell, backend);
    assert!(
        visible(&kernel.startup).contains("ck-startup-output"),
        "{}",
        printable(&kernel.startup)
    );
    let run = kernel.run("ck-greet");
    assert_contains(&run, "ck-greeting");
    assert!(!run.text().contains("ck-startup-output"));
    let ShellMessage::Hello { shell: name, capabilities, .. } = &kernel.hello else {
        unreachable!()
    };
    assert_eq!(name, shell.kind.name());
    assert!(!capabilities.is_empty());
}

/// Spec §4.4 items 2 and 3, §4.5 rule 1: markers enclose exactly each run's output; the
/// shell's own prompt is never drawn and nothing is written between runs.
pub fn markers_enclose_exactly_the_output(shell: &Shell, backend: &PtyBackend) {
    let dialect = Dialect(shell.kind);
    let mut kernel = hermetic(shell, backend);
    let first = kernel.run(&dialect.echo("ck-first"));
    let second = kernel.run(&dialect.echo("ck-second"));
    assert_contains(&first, "ck-first");
    assert!(!first.text().contains("ck-second"));
    assert_contains(&second, "ck-second");
    assert!(!second.text().contains("ck-first"));
    assert_eq!((first.exit, second.exit), (Some(0), Some(0)));
    let all = kernel.bytes();
    let between = visible(&all[first.output_to..second.started.output_from]);
    assert!(
        between.trim().is_empty(),
        "nothing visible between two runs, got {:?}",
        printable(&all[first.output_to..second.started.output_from])
    );
    let everything = visible(&all);
    assert!(!everything.contains("CKPROMPT"), "the shell's prompt was drawn: {}", kernel.dump());
    // The start-up output contains no prompt either (PowerShell's would be `PS …>`).
    assert!(!visible(&kernel.startup).contains("PS "), "{}", printable(&kernel.startup));
}

/// Spec §4.4 item 1, §4.1: the shell's normal parsing; functions, aliases, and variables
/// defined in one run are there in the next, as at a prompt.
pub fn definitions_persist_across_runs(shell: &Shell, backend: &PtyBackend) {
    let dialect = Dialect(shell.kind);
    let mut kernel = hermetic(shell, backend);
    assert_eq!(kernel.run(&dialect.set_var("ck_var", "kept")).exit, Some(0));
    assert_eq!(kernel.run(&dialect.define_function("ck-fn", "ck-function-ran")).exit, Some(0));
    assert_eq!(kernel.run(&dialect.define_alias("ck-al", "ck-alias-ran")).exit, Some(0));
    assert_contains(&kernel.run(&dialect.print_var("ck_var")), "value=kept");
    assert_contains(&kernel.run("ck-fn"), "ck-function-ran");
    assert_contains(&kernel.run("ck-al"), "ck-alias-ran");
}

/// Spec §4.1: the working directory and the environment persist; `finished` reports the
/// directory in the shell's own syntax; a child process sees the environment.
pub fn directory_and_environment_persist(shell: &Shell, backend: &PtyBackend) {
    let dialect = Dialect(shell.kind);
    let mut kernel = hermetic(shell, backend);
    let name = "dir \u{e9} \u{65e5}\u{672c}";
    std::fs::create_dir(kernel.work.join(name)).expect("directory");
    let cd = kernel.run(&dialect.cd(name));
    assert_eq!(cd.exit, Some(0), "{}", printable(&cd.output));
    assert!(cd.cwd.ends_with(name), "finished reports {:?}", cd.cwd);
    assert_contains(&kernel.run(&dialect.print_cwd()), name);
    kernel.run(&dialect.set_env("CK_ENV", "ck-env-value"));
    assert_contains(&kernel.run(&dialect.print_env_in_child("CK_ENV")), "env=ck-env-value");
}

/// Spec §4.4 item 3: the end marker carries the exit status as the shell reports it.
pub fn exit_statuses(shell: &Shell, backend: &PtyBackend) {
    let dialect = Dialect(shell.kind);
    let mut kernel = hermetic(shell, backend);
    assert_eq!(kernel.run(&dialect.echo("ok")).exit, Some(0));
    assert_eq!(kernel.run(&dialect.native_exit(3)).exit, Some(3));
    let (failing, status) = dialect.failing_builtin();
    let run = kernel.run(&failing);
    assert_eq!(run.exit, Some(status), "{}", printable(&run.output));
    // A shell command's failure after a native program's: not the stale native code.
    assert_eq!(kernel.run(&dialect.native_exit(5)).exit, Some(5));
    assert_eq!(kernel.run(&failing).exit, Some(status));
    assert_eq!(kernel.run(&dialect.echo("ok")).exit, Some(0));
}

/// Spec §4.4 item 4: input typed during a run that the program never reads is discarded
/// before the next run, counted, and never becomes input of the next run.
pub fn type_ahead_is_discarded_and_counted(shell: &Shell, backend: &PtyBackend) {
    let dialect = Dialect(shell.kind);
    let mut kernel = hermetic(shell, backend);
    let started = kernel.start_run(&dialect.sleep(2));
    std::thread::sleep(Duration::from_millis(300));
    let typed: &[u8] = match shell.kind {
        ShellKind::Pwsh | ShellKind::WindowsPowerShell => b"$ckTyped = 'typed'\r",
        _ => b"ck_typed=typed\r",
    };
    kernel.type_keys(typed);
    kernel.finish_run(started, TIMEOUT);
    let var = if matches!(shell.kind, ShellKind::Pwsh | ShellKind::WindowsPowerShell) {
        "ckTyped"
    } else {
        "ck_typed"
    };
    let next = kernel.run(&dialect.print_var(var));
    assert_contains(&next, "unset");
    assert!(
        next.started.discarded >= (typed.len() as u64) - 1,
        "{} bytes discarded, {} typed",
        next.started.discarded,
        typed.len()
    );
    let after = kernel.run(&dialect.echo("ck-after"));
    assert_eq!(after.started.discarded, 0, "reported once");
}

/// Spec §4.4 item 5: Ctrl-C ends the run's foreground program and the kernel goes back to its
/// loop with its state intact; the host classifies the run as Interrupted. Both a command of
/// the shell's own and a separate program.
pub fn interrupt_returns_to_the_loop_with_state_intact(shell: &Shell, backend: &PtyBackend) {
    let dialect = Dialect(shell.kind);
    let mut kernel = hermetic(shell, backend);
    kernel.run(&dialect.set_var("ck_state", "intact"));
    for long in [dialect.sleep(60), dialect.native_wait(60)] {
        let started = kernel.start_run(&long);
        std::thread::sleep(Duration::from_millis(500));
        let sent = Instant::now();
        kernel.pty.interrupt().expect("Ctrl-C");
        let run = kernel.finish_run(started, Duration::from_secs(20));
        eprintln!(
            "{:?} interrupt of {long:?}: run ended {:?} after Ctrl-C, exit {:?}",
            shell.kind,
            sent.elapsed(),
            run.exit
        );
        assert!(sent.elapsed() < Duration::from_secs(15), "the program ended on Ctrl-C");
    }
    assert_contains(&kernel.run(&dialect.print_var("ck_state")), "value=intact");
    assert_eq!(kernel.run(&dialect.echo("ck-alive")).exit, Some(0));
}

/// Spec §4.4 item 6: `exit` ends the kernel session normally, with its status.
pub fn exit_ends_the_session(shell: &Shell, backend: &PtyBackend) {
    let dialect = Dialect(shell.kind);
    let mut kernel = hermetic(shell, backend);
    kernel.run(&dialect.echo("ck-before-exit"));
    let _started = kernel.start_run(&dialect.exit(7));
    let status = kernel.pty.wait(TIMEOUT).expect("wait");
    assert_eq!(status, Some(console_domain::ExitStatus::Code(7)));
    assert_channel_ends_with_the_shell(shell, &kernel);
}

/// The channel ends with the shell. Not observable through the test relay: the MSYS2 process
/// that started the relay keeps an inherited copy of the channel until the relay ends.
fn assert_channel_ends_with_the_shell(shell: &Shell, kernel: &Kernel) {
    if shell.relay.is_some() {
        eprintln!("NOTE: the end of the channel is not observable through the test relay");
        return;
    }
    assert!(kernel.channel_ended(TIMEOUT), "the channel ends with the shell");
}

/// Spec §4.4 item 6: `exec` replaces the shell; the session ends with the program's status.
/// PowerShell has no `exec`.
pub fn exec_ends_the_session(shell: &Shell, backend: &PtyBackend) {
    if matches!(shell.kind, ShellKind::Pwsh | ShellKind::WindowsPowerShell) {
        eprintln!("SKIP: PowerShell has no exec");
        return;
    }
    let mut kernel = hermetic(shell, backend);
    let _started = kernel.start_run("exec sh -c 'exit 5'");
    let status = kernel.pty.wait(TIMEOUT).expect("wait");
    assert_eq!(status, Some(console_domain::ExitStatus::Code(5)));
    assert_channel_ends_with_the_shell(shell, &kernel);
}

/// Spec §4.8, F-010: completion through the shell's own completion system, within the 150 ms
/// deadline on an idle kernel (indicative on this machine).
pub fn completion_through_the_shells_system(shell: &Shell, backend: &PtyBackend) {
    let dialect = Dialect(shell.kind);
    let mut kernel = hermetic(shell, backend);
    let (prefix, full) = dialect.command_prefix();
    let mut latencies = Vec::new();
    for req in 1..=3 {
        let (reply, took) = kernel.request(&HostMessage::Complete {
            req,
            before: prefix.into(),
            after: String::new(),
        });
        latencies.push(took);
        let ShellMessage::Completions { req: got, replaced, items } = reply else {
            panic!("{reply:?}")
        };
        assert_eq!(got, req);
        assert_eq!(replaced, prefix);
        assert!(items.iter().any(|item| item == full), "{full} not in {items:?}");
    }
    if let Some(define) = dialect.define_completion() {
        assert_eq!(kernel.run(&define).exit, Some(0));
        let (reply, _) = kernel.request(&HostMessage::Complete {
            req: 9,
            before: "ck-cmd ck-".into(),
            after: String::new(),
        });
        let ShellMessage::Completions { items, .. } = reply else { panic!("{reply:?}") };
        assert!(
            items.contains(&"ck-alpha".to_owned()) && items.contains(&"ck-beta".to_owned()),
            "{items:?}"
        );
    }
    eprintln!("{:?} completion latency (first, second, third): {latencies:?}", shell.kind);
}

/// Spec §4.8: every run is in the shell's own history, and `add-history` adds a text without
/// running it.
pub fn history(shell: &Shell, backend: &PtyBackend) {
    let dialect = Dialect(shell.kind);
    let mut kernel = hermetic(shell, backend);
    let ran = dialect.echo("ck-ran-entry");
    kernel.run(&ran);
    let added = dialect.echo("ck-added-entry");
    kernel.send(&HostMessage::AddHistory { text: added.clone() });
    let tail = kernel.run(&dialect.history_tail(2));
    let text = tail.text();
    assert!(text.contains(&ran), "{text}");
    assert!(text.contains(&added), "{text}");
}

/// Known gap, PowerShell (K.md): PSReadLine's history, the file other terminals read, gets
/// neither the runs nor `add-history`. PSReadLine builds its history only inside its own
/// `ReadLine`, which the kernel replaces; until then its history methods fail. This test pins
/// the observed behaviour so that a change (a fix, or a PSReadLine that behaves otherwise) is
/// seen. Other shells: nothing to check.
pub fn known_gap_psreadline_history_is_not_updated(shell: &Shell, backend: &PtyBackend) {
    if !matches!(shell.kind, ShellKind::Pwsh | ShellKind::WindowsPowerShell) {
        return;
    }
    let mut kernel = hermetic(shell, backend);
    kernel.run("Write-Output 'ck-ran-entry'");
    let probe = kernel.run(
        "try { $n = [Microsoft.PowerShell.PSConsoleReadLine]::GetHistoryItems().Count; 'readline-items=' + $n } catch { 'readline-failed' }",
    );
    assert_contains(&probe, "readline-failed");
}

/// Spec §4.5 rule 2, Scenario G: output of a background program while no run is in progress
/// belongs to no run.
pub fn background_output_belongs_to_no_run(shell: &Shell, backend: &PtyBackend) {
    let dialect = Dialect(shell.kind);
    let mut kernel = hermetic(shell, backend);
    let started = Instant::now();
    let run = kernel.run(&dialect.background_print("ck-background"));
    assert!(started.elapsed() < Duration::from_secs(5), "the run returned at once");
    assert!(!run.text().contains("ck-background"));
    let deadline = Instant::now() + Duration::from_secs(15);
    while !visible(&kernel.bytes()[run.output_to..]).contains("ck-background") {
        assert!(Instant::now() < deadline, "no background output: {}", kernel.dump());
        std::thread::sleep(Duration::from_millis(100));
    }
    let next = kernel.run(&dialect.echo("ck-next"));
    assert!(!next.text().contains("ck-background"));
}

/// Spec §15.1 "multi-line commands": a text of several lines runs as one command.
pub fn multi_line_commands(shell: &Shell, backend: &PtyBackend) {
    let mut kernel = hermetic(shell, backend);
    let run = kernel.run(&Dialect(shell.kind).multi_line());
    assert_eq!(run.exit, Some(0), "{}", printable(&run.output));
    assert_contains(&run, "sum=42");
}

/// Spec §4.4 item 8: no token appears in the shell's environment or in a child's, nor on the
/// command line; the channel variable is gone from the environment.
pub fn nothing_secret_in_environments_or_command_lines(shell: &Shell, backend: &PtyBackend) {
    let dialect = Dialect(shell.kind);
    let mut kernel = hermetic(shell, backend);
    // With "export every assignment" on, the kernel's own variables must still not be exported.
    if let Some(on) = dialect.allexport_on() {
        assert_eq!(kernel.run(on).exit, Some(0));
    }
    kernel.run(&dialect.echo("ck-one"));
    let dump = kernel.run(&dialect.environment_dump());
    let text = dump.text();
    assert!(text.contains("PATH=") || text.contains("Path="), "{text}");
    assert!(!text.contains("CONSOLE_KERNEL"), "{text}");
    for token in &kernel.tokens {
        let hex = token.to_hex();
        assert!(!text.contains(&hex), "a token in an environment");
        assert!(!kernel.plan.args.iter().any(|arg| arg.contains(&hex)));
        assert!(!kernel.plan.env.iter().any(|(k, v)| k.contains(&hex) || v.contains(&hex)));
    }
}

/// Spec §4.3: a marker with a wrong token is not a boundary; the run goes on and ends at its
/// real end marker.
pub fn a_marker_with_a_wrong_token_is_no_boundary(shell: &Shell, backend: &PtyBackend) {
    let dialect = Dialect(shell.kind);
    let mut kernel = hermetic(shell, backend);
    let wrong = "0".repeat(32);
    let started =
        kernel.start_run_for(|id| dialect.write_osc(&format!("E;{id};{wrong};0"), "ck-after-fake"));
    let run = kernel.finish_run(started, TIMEOUT);
    assert_contains(&run, "ck-after-fake");
    assert!(
        crate::harness::find(&run.output, wrong.as_bytes()).is_some(),
        "the fake is inside the run"
    );
}

/// Spec §4.3 ("only the shell process that inherited it can use it"): a program the shell
/// starts does not hold the channel. Seen from the host's end: when the shell exits while such
/// a program still runs, the pipe from the shell ends at once (no other writer), and writing to
/// the pipe to the shell fails (no other reader). On Windows this holds because of k0 `rebind`.
///
/// Not for the test relay (Git Bash): there the MSYS2 process that started the relay keeps the
/// channel, which the test observes and reports.
pub fn programs_the_shell_starts_and_the_channel(shell: &Shell, backend: &PtyBackend) {
    let dialect = Dialect(shell.kind);
    let mut kernel = hermetic(shell, backend);
    kernel.run(&dialect.background_wait(20));
    let _started = kernel.start_run(&dialect.exit(0));
    kernel.pty.wait(TIMEOUT).expect("wait").expect("the shell exited");
    let since = Instant::now();
    let ended = kernel.channel_ended(Duration::from_secs(5));
    let no_reader = kernel.try_send(&HostMessage::RenderPrompt { req: 1 }).is_err();
    eprintln!(
        "{:?}: while a program the shell started runs, after the shell's exit: the pipe from the \
         shell ended {ended} ({:?}); writing to the shell failed {no_reader}",
        shell.kind,
        since.elapsed()
    );
    if shell.relay.is_some() {
        assert!(!ended, "the test relay's MSYS2 parent no longer holds the channel: update K.md");
        return;
    }
    assert!(ended, "a program the shell started holds the pipe from the shell");
    assert!(no_reader, "a program the shell started holds the pipe to the shell");
}

/// k0 `rebind` (Windows, spec §4.3): neither a program started by a run nor one started by the
/// user's profile (before hello, while the channel's inherited handles were inheritable) can
/// read or write the channel. The probe (this test binary, `probe.rs`) looks at every number the
/// channel had in the shell, and reports `absent`, `dead`, or `live` for each.
///
/// * **Windows (PowerShell):** the inherited numbers and the two `rebind` gave. A program a run
///   starts holds none of them; the profile's program holds the inherited ones, but their pipes
///   are dead.
/// * **bash:** the inherited numbers and 62/63, where the kernel keeps the channel: none held
///   by either program (startup files and runs execute with the channel closed). **zsh:** the
///   inherited numbers (the kernel's own copies are close-on-exec at numbers the test does not
///   know). **fish:** expected known gap until the `begin … end` wrapping is verified (K.md):
///   fish cannot make the inherited descriptors close-on-exec, so both programs reach them.
///   POSIX: pending (EC2).
pub fn programs_cannot_reach_the_channel(shell: &Shell, backend: &PtyBackend) {
    if shell.relay.is_some() {
        eprintln!("SKIP: the test relay is not a product path");
        return;
    }
    let powershell = matches!(shell.kind, ShellKind::Pwsh | ShellKind::WindowsPowerShell);
    let exe = std::env::current_exe().expect("this test binary").display().to_string();
    let args = "--exact probe::channel_probe --nocapture --test-threads 1";
    let kind = shell.kind;
    let setup = |home: &Path| {
        let go = home.join("ck-probe-go.txt").display().to_string();
        let (path, text) = match kind {
            ShellKind::Pwsh | ShellKind::WindowsPowerShell => (
                crate::harness::powershell_profile(kind, home),
                format!(
                    "$env:CK_PROBE = 'profile;' + $env:CONSOLE_KERNEL_CHANNEL + ';{go}'\n\
                     Start-Process -NoNewWindow -FilePath '{exe}' -ArgumentList '--exact','probe::channel_probe','--nocapture','--test-threads','1'\n\
                     Remove-Item Env:CK_PROBE\n"
                ),
            ),
            ShellKind::Fish => (
                home.join(".config/fish/config.fish"),
                format!("env CK_PROBE='profile;;{go}' '{exe}' {args} &\n"),
            ),
            // zsh and bash also start a probe from a prompt hook (once) and, bash, from a
            // completion function: user code the kernel calls between runs.
            ShellKind::Zsh => (
                home.join(".zshrc"),
                format!(
                    "CK_PROBE='profile;;{go}' '{exe}' {args} &\n\
                     ck_probe_hook() {{ if [[ -z $ck_probe_hook_done ]]; then ck_probe_hook_done=1; CK_PROBE='hook;;{go}' '{exe}' {args} & fi }}\n\
                     precmd_functions+=(ck_probe_hook)\n"
                ),
            ),
            ShellKind::Bash => (
                home.join(".bashrc"),
                format!(
                    "CK_PROBE='profile;;{go}' '{exe}' {args} &\n\
                     ck_probe_hook() {{ if [[ -z $ck_probe_hook_done ]]; then ck_probe_hook_done=1; CK_PROBE='hook;;{go}' '{exe}' {args} & fi; }}\n\
                     PROMPT_COMMAND=ck_probe_hook\n\
                     _ck_probe_complete() {{ CK_PROBE='completion;;{go}' '{exe}' {args} & COMPREPLY=(ck-x); }}\n\
                     complete -F _ck_probe_complete ck-probecmd\n"
                ),
            ),
        };
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        std::fs::write(path, text).expect("startup file");
    };
    let mut kernel =
        Kernel::start(shell, backend, &Options { setup: &setup, ..Options::default() });
    let mut names = kernel.channel_names.clone();
    if shell.kind == ShellKind::Bash {
        names.extend(["62".to_owned(), "63".to_owned()]);
    }
    // The Windows profile probe knows the inherited names (it read the variable); the others
    // learn all of them from the go file.
    let go_names = if powershell { names[2..].join(",") } else { names.join(",") };
    if powershell {
        assert_eq!(names.len(), 4, "inherited and rebound names: {names:?}");
    }
    let go = kernel.home().join("ck-probe-go.txt");
    std::fs::write(&go, format!("{go_names}\n")).expect("go file");
    let report = |kernel: &Kernel, label: &str| -> String {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let text = visible(&kernel.bytes());
            if let Some(at) = text.find(&format!("CKPROBE {label}")) {
                break text[at..].lines().next().unwrap_or_default().to_owned();
            }
            assert!(
                Instant::now() < deadline,
                "no report from the {label} probe: {}",
                kernel.dump()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let profile_line = report(&kernel, "profile");
    // The prompt hook's probe (started before hello) and the completion function's probe.
    let mut hook_lines = Vec::new();
    if matches!(shell.kind, ShellKind::Bash | ShellKind::Zsh) {
        hook_lines.push(report(&kernel, "hook"));
    }
    if shell.kind == ShellKind::Bash {
        let (_, _) = kernel.request(&HostMessage::Complete {
            req: 77,
            before: "ck-probecmd x".into(),
            after: String::new(),
        });
        hook_lines.push(report(&kernel, "completion"));
    }
    for line in &hook_lines {
        let states: Vec<&str> = line.split(' ').skip(2).collect();
        assert!(states.iter().all(|s| *s == "absent"), "{line}");
    }
    let all = names.join(",");
    let run = kernel.run(&match shell.kind {
        ShellKind::Pwsh | ShellKind::WindowsPowerShell => {
            format!("$env:CK_PROBE = 'run;{all}'; & '{exe}' {args}; Remove-Item Env:CK_PROBE")
        }
        ShellKind::Fish => format!("env CK_PROBE='run;{all}' '{exe}' {args}"),
        ShellKind::Bash | ShellKind::Zsh => format!("CK_PROBE='run;{all}' '{exe}' {args}"),
    });
    // libtest prints its own `test probe::channel_probe ... ` in front of the report.
    let run_text = run.text();
    let run_line = run_text
        .find("CKPROBE run")
        .and_then(|at| run_text[at..].lines().next())
        .unwrap_or_else(|| panic!("no report from the run's probe: {run_text}"))
        .to_owned();
    eprintln!("{:?} channel names {names:?}\n  {profile_line}\n  {run_line}", shell.kind);
    let states = |line: &str, label: &str| -> Vec<String> {
        line.trim()
            .strip_prefix(&format!("CKPROBE {label} "))
            .unwrap_or_else(|| panic!("{line}"))
            .split(' ')
            .map(str::to_owned)
            .collect()
    };
    let (profile, run) = (states(&profile_line, "profile"), states(&run_line, "run"));
    match shell.kind {
        ShellKind::Pwsh | ShellKind::WindowsPowerShell => {
            assert_eq!(profile, ["dead", "dead", "absent", "absent"]);
            assert_eq!(run, ["absent"; 4]);
        }
        ShellKind::Fish => {
            // Known gap (K.md), pinned so that a fix is seen.
            assert_eq!(&profile[..2], ["live", "live"]);
            assert_eq!(&run[..2], ["live", "live"]);
        }
        ShellKind::Bash | ShellKind::Zsh => {
            assert!(profile.iter().all(|s| s == "absent"), "{profile:?}");
            assert!(run.iter().all(|s| s == "absent"), "{run:?}");
        }
    }
    // The channel still works.
    assert_eq!(kernel.run(&Dialect(shell.kind).echo("ck-after-probes")).exit, Some(0));
}

/// Spec §5.8 item 4: every run on Windows starts with the console's code pages at UTF-8
/// (65001), also after a run that switched them (a ConPTY session starts on the OEM page, and a
/// program that switches it leaves it switched, `docs/progress/spikes/E1.md` §4). Seen through
/// a program that writes UTF-8 bytes, which the console decodes with its output code page.
pub fn code_page_is_utf8_in_every_run(shell: &Shell, backend: &PtyBackend) {
    if !windows() || !matches!(shell.kind, ShellKind::Pwsh | ShellKind::WindowsPowerShell) {
        eprintln!("SKIP: console code pages are the concern of Windows kernels (PowerShell)");
        return;
    }
    let mut kernel = hermetic(shell, backend);
    std::fs::write(kernel.work.join("ck-utf8.txt"), "ck-\u{e9}-\u{2713}-\u{65e5}\n").expect("file");
    let show = "cmd.exe /d /c type ck-utf8.txt";
    assert_contains(&kernel.run(show), "ck-\u{e9}-\u{2713}-\u{65e5}");
    let switched = kernel.run("chcp.com 437");
    assert_contains(&switched, "437");
    assert_contains(&kernel.run(show), "ck-\u{e9}-\u{2713}-\u{65e5}");
    assert_contains(&kernel.run("chcp.com"), "65001");
}

/// Spec §4.4 item 1 (review blocker, round 3): text the shell would not run at once ends as a
/// run of its own and never leaks into the next one. Empty text ends with status 0; incomplete
/// text (an open block) ends with a non-zero status, unexecuted, instead of leaving the shell
/// waiting for a continuation line.
pub fn incomplete_and_empty_text(shell: &Shell, backend: &PtyBackend) {
    let dialect = Dialect(shell.kind);
    let mut kernel = hermetic(shell, backend);
    for empty in ["", "   ", "\n"] {
        let run = kernel.run(empty);
        assert_eq!(run.exit, Some(0), "empty text {empty:?}: {}", printable(&run.output));
    }
    let incomplete = kernel.run(&dialect.incomplete_text());
    assert!(
        matches!(incomplete.exit, Some(code) if code != 0),
        "{:?}: {}",
        incomplete.exit,
        printable(&incomplete.output)
    );
    assert!(!incomplete.text().contains("ck-incomplete"), "it ran: {}", incomplete.text());
    eprintln!(
        "{:?} incomplete text: exit {:?}, output {:?}",
        shell.kind,
        incomplete.exit,
        incomplete.text().trim()
    );
    for word in ["ck-after", "ck-again"] {
        let after = kernel.run(&dialect.echo(word));
        assert_eq!(after.exit, Some(0), "{}", printable(&after.output));
        assert_contains(&after, word);
        assert!(
            !after.text().contains("ck-incomplete"),
            "the incomplete text leaked: {}",
            after.text()
        );
    }
}

/// Spec §4.4 items 3 and 5 (review item 6): Ctrl-C that arrives as a run ends, just before,
/// during, or just after its end, never loses the end marker, and the kernel goes on.
pub fn interrupt_at_the_end_of_a_run(shell: &Shell, backend: &PtyBackend) {
    let dialect = Dialect(shell.kind);
    let mut kernel = hermetic(shell, backend);
    for i in 0..8u64 {
        let started = kernel.start_run(&dialect.sleep_ms(300));
        std::thread::sleep(Duration::from_millis(240 + 15 * i));
        kernel.pty.interrupt().expect("Ctrl-C");
        kernel.finish_run(started, Duration::from_secs(20));
        let word = format!("ck-alive-{i}");
        assert_contains(&kernel.run(&dialect.echo(&word)), &word);
    }
}

/// Review item 7 (PowerShell): the loop puts itself back when a run removes or replaces its
/// parts (its read step, its state variable, PSReadLine re-imported, the prompt), and it calls
/// no cmdlet that a user's function or alias of the same name could replace.
pub fn the_loop_survives_runs_that_replace_its_parts(shell: &Shell, backend: &PtyBackend) {
    if !matches!(shell.kind, ShellKind::Pwsh | ShellKind::WindowsPowerShell) {
        eprintln!("SKIP: the PowerShell kernel's own functions");
        return;
    }
    let mut kernel = hermetic(shell, backend);
    let replacements = [
        "Remove-Item -Path Function:\\PSConsoleHostReadLine",
        "Remove-Variable -Name __ConsoleKernel -Scope Global",
        "Import-Module PSReadLine -Force",
        "function global:Set-Item { throw 'shadowed' }; function global:Add-History { throw 'shadowed' }; \
         function global:Where-Object { throw 'shadowed' }; Set-Alias -Name Get-Date -Value Get-Process -Scope Global; \
         Remove-Item -Path Function:\\PSConsoleHostReadLine",
        "function global:prompt { 'CKTHEME> ' }",
    ];
    for (i, text) in replacements.iter().enumerate() {
        let run = kernel.run(text);
        eprintln!("{:?} after {text:?}: exit {:?}", shell.kind, run.exit);
        let word = format!("ck-alive-{i}");
        assert_contains(&kernel.run(&format!("Write-Output '{word}'")), &word);
    }
    // With the shadowing functions still defined, add-history and is-complete work.
    kernel.send(&HostMessage::AddHistory { text: "Write-Output ck-added-after".into() });
    let tail = kernel.run("Get-History -Count 1 | ForEach-Object { 'engine:' + $_.CommandLine }");
    assert_contains(&tail, "engine:Write-Output ck-added-after");
    let (reply, _) = kernel.request(&HostMessage::IsComplete { req: 5, text: "if (1) {".into() });
    assert_eq!(reply, ShellMessage::Completeness { req: 5, state: Completeness::Incomplete });
}

/// Review item 2 (bash): the user's DEBUG trap, also one a prompt hook installs the way
/// bash-preexec does, fires only with the channel closed, and still fires in runs; runs see the
/// user's own SIGINT disposition (the kernel ignores SIGINT only in its own code).
pub fn user_traps_and_the_channel(shell: &Shell, backend: &PtyBackend) {
    if shell.kind != ShellKind::Bash {
        eprintln!("SKIP: bash's DEBUG trap and SIGINT handling");
        return;
    }
    let setup = |home: &Path| {
        std::fs::write(
            home.join(".bashrc"),
            "ck_dbg() { if { : >&63; } 2>/dev/null || { : <&62; } 2>/dev/null; then ck_dbg_open=$((ck_dbg_open+1)); else ck_dbg_closed=$((ck_dbg_closed+1)); fi; }\n\
             ck_install() { trap ck_dbg DEBUG; }\n\
             PROMPT_COMMAND=ck_install\n",
        )
        .expect(".bashrc");
    };
    let mut kernel =
        Kernel::start(shell, backend, &Options { setup: &setup, ..Options::default() });
    kernel.run("true");
    assert_contains(&kernel.run("trap -p DEBUG"), "ck_dbg");
    let counts = kernel.run("echo \"ck-dbg open=${ck_dbg_open:-0} closed=${ck_dbg_closed:-0}\"");
    let text = counts.text();
    assert!(text.contains("ck-dbg open=0 closed="), "{text}");
    assert!(!text.contains("closed=0"), "the trap never fired in a run: {text}");
    // No SIGINT disposition of the user's: a run sees none (not the kernel's "ignore").
    let none = kernel.run("echo \"ck-int[$(trap -p INT)]\"");
    assert_contains(&none, "ck-int[]");
    kernel.run("trap 'echo ck-int-trap' INT");
    kernel.run("true");
    assert_contains(&kernel.run("trap -p INT"), "echo ck-int-trap");
    kernel.run("trap - INT");
    assert_contains(&kernel.run("echo \"ck-int[$(trap -p INT)]\""), "ck-int[]");
}

/// Review item 9 (k0 framing): text crosses the channel byte for byte, also `%`, `+`, quotes,
/// a backslash, CR, tab, non-ASCII, and 200 KB of it; text with NUL cannot be sent. Shown by
/// the SHA-256 of what the shell received (PowerShell: the text `add-history` stored; POSIX
/// shells: the run's own text, as a here-document or a quoted word). On Linux, a directory name
/// that is not UTF-8 travels in `finished` as bytes and arrives with the bad byte replaced.
pub fn text_round_trips_exactly(shell: &Shell, backend: &PtyBackend) {
    use sha2::{Digest, Sha256};
    let dialect = Dialect(shell.kind);
    let powershell = matches!(shell.kind, ShellKind::Pwsh | ShellKind::WindowsPowerShell);
    let mut kernel = hermetic(shell, backend);
    let special = "ck % + %25 \" ' \\ $x `n \u{e9} \u{65e5}\u{672c} \u{1f680} tab\tcr\rend";
    let long: String =
        (0..20_000).map(|i| if i % 7 == 0 { "\u{e9}\u{65e5}" } else { "abcdefghij" }).collect();
    for payload in [special, long.as_str()] {
        let (hashed, command) = if powershell {
            kernel.send(&HostMessage::AddHistory { text: payload.to_owned() });
            (
                payload.to_owned(),
                "$ckH = (Microsoft.PowerShell.Core\\Get-History -Count 1).CommandLine; \
                 [BitConverter]::ToString([Security.Cryptography.SHA256]::Create().ComputeHash([Text.Encoding]::UTF8.GetBytes($ckH))).Replace('-','').ToLowerInvariant()"
                    .to_owned(),
            )
        } else if shell.relay.is_some() {
            // MSYS2's bash parser drops CR from command text (the variable holding the text
            // keeps it; `igncr` is off): a trait of Git Bash, which runs at Prompt level.
            (format!("{}\n", payload.replace('\r', "")), dialect.hash_of_literal(payload))
        } else {
            (format!("{payload}\n"), dialect.hash_of_literal(payload))
        };
        let expected: String =
            Sha256::digest(hashed.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
        let run = kernel.run(&command);
        assert!(
            run.text().contains(&expected),
            "{} bytes: expected {expected} in {:?}",
            payload.len(),
            run.text()
        );
    }
    let nul = HostMessage::Run {
        run_id: console_domain::ids::RunId::new(),
        token: console_kernel::Token::generate().expect("token"),
        text: "echo a\0b".into(),
    };
    let refused = kernel.try_send(&nul).expect_err("NUL is refused");
    assert_eq!(refused.kind(), std::io::ErrorKind::InvalidInput);
    assert_contains(&kernel.run(&dialect.echo("ck-after-nul")), "ck-after-nul");
    if !windows() && matches!(shell.kind, ShellKind::Bash | ShellKind::Zsh) {
        let run = kernel.run("mkdir $'ck-\\xe9' && cd $'ck-\\xe9'");
        assert_eq!(run.exit, Some(0), "{}", printable(&run.output));
        assert!(run.cwd.ends_with("ck-\u{fffd}"), "{:?}", run.cwd);
    }
}

/// Spec §4.3 messages `is-complete` and `render-prompt` (P1): answered where the kernel says
/// it can.
pub fn optional_requests(shell: &Shell, backend: &PtyBackend) {
    let kernel = hermetic(shell, backend);
    let ShellMessage::Hello { capabilities, .. } = kernel.hello.clone() else { unreachable!() };
    let (reply, _) = kernel.request(&HostMessage::IsComplete { req: 1, text: "if (1) {".into() });
    let ShellMessage::Completeness { req: 1, state } = reply else { panic!("{reply:?}") };
    if capabilities.iter().any(|c| c == "is-complete") {
        assert_eq!(state, Completeness::Incomplete);
    }
    if capabilities.iter().any(|c| c == "render-prompt") {
        let (reply, _) = kernel.request(&HostMessage::RenderPrompt { req: 2 });
        let ShellMessage::Prompt { req: 2, text } = reply else { panic!("{reply:?}") };
        assert!(text.contains("CKPROMPT"), "{text:?}");
    }
}

/// Spec §4.4 item 9 and §19.2 Spike K: the bootstrap starts with the machine user's real
/// configuration (profiles as they are, the machine's execution policy, Microsoft Defender as
/// configured). No command runs in this session, so no history file is written.
pub fn real_configuration_starts(shell: &Shell, backend: &PtyBackend) {
    let kernel = Kernel::start(shell, backend, &Options { home: Home::Real, ..Options::default() });
    eprintln!(
        "{:?} with the real configuration: hello {:?}, {} bytes of start-up output",
        shell.kind,
        kernel.hello,
        kernel.startup.len()
    );
}

/// Spec M-05: submit → the kernel reports the run started (the start marker arrives), per
/// shell. Printed; indicative only (the machine is in use).
pub fn m05_submit_to_running(shell: &Shell, backend: &PtyBackend) {
    let dialect = Dialect(shell.kind);
    let mut kernel = hermetic(shell, backend);
    kernel.run(&dialect.echo("warm-up"));
    let mut samples: Vec<Duration> =
        (0..30).map(|_| kernel.run(&dialect.echo("m05")).started.submit_to_running).collect();
    samples.sort();
    let at = |q: f64| samples[((samples.len() as f64 - 1.0) * q).round() as usize];
    eprintln!(
        "M-05 {:?} on {}: n={} p50={:?} p95={:?} max={:?}",
        shell.kind,
        if windows() { "Windows (pinned ConPTY)" } else { std::env::consts::OS },
        samples.len(),
        at(0.5),
        at(0.95),
        samples[samples.len() - 1]
    );
}

//! The kernel contract suite (spec §15.1 "Kernel contract tests", §4.4 items 1–9): the same
//! tests for every shell. Each function takes the shell found on this machine and the
//! pseudoterminal backend; `main.rs` instantiates them per shell.

use std::path::Path;
use std::time::{Duration, Instant};

use console_kernel::{Completeness, HostMessage, ShellKind, ShellMessage};
use console_pty::PtyBackend;

use crate::dialect::Dialect;
use crate::harness::{
    Finished, Home, Kernel, Options, START_TIMEOUT, Shell, TIMEOUT, printable, visible, windows,
};

/// The suite runs Full-level kernels; cmd has none (`Shell::find` never gives one).
const FULL_ONLY: &str = "the contract suite runs Full-level kernels only, and cmd has none";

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
    if shell.kind == ShellKind::Fish && std::env::consts::OS != "linux" {
        // Known gap (K.md): fish's `read` has no timeout; the kernel drains the terminal with
        // GNU dd, which only Linux has. Pinned so that a fix is seen; the kernel goes on.
        eprintln!(
            "fish type-ahead (known gap): discarded {}, next run {:?}",
            next.started.discarded,
            next.text()
        );
        assert_eq!(next.started.discarded, 0);
        assert_contains(&kernel.run(&dialect.echo("ck-after")), "ck-after");
        return;
    }
    assert_contains(&next, "unset");
    assert!(
        next.started.discarded >= (typed.len() as u64) - 1,
        "{} bytes discarded, {} typed",
        next.started.discarded,
        typed.len()
    );
    let after = kernel.run(&dialect.echo("ck-after"));
    assert_eq!(after.started.discarded, 0, "reported once");
    if matches!(shell.kind, ShellKind::Pwsh | ShellKind::WindowsPowerShell) {
        // Host 1.1 "Completion": the Ctrl-C of a withdrawn run reaches the idle kernel, which
        // takes Ctrl-C as a key between runs. It is no typed text: discarded, not counted.
        kernel.type_keys(b"\x03");
        std::thread::sleep(Duration::from_millis(300));
        let next = kernel.run(&dialect.echo("ck-after-ctrl-c"));
        assert_contains(&next, "ck-after-ctrl-c");
        assert_eq!(next.started.discarded, 0, "a Ctrl-C is not counted");
    }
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
        // POSIX bash and zsh report a program that SIGINT ended as 128 + 2, as at a prompt.
        if !windows() && matches!(shell.kind, ShellKind::Bash | ShellKind::Zsh) {
            assert_eq!(run.exit, Some(130), "{long}");
        }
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

/// Spec §4.8, F-010: completion through the shell's own completion system (zsh: compsys, which
/// the kernel initialises at the first request when the startup files did not), within the
/// 150 ms deadline on an idle kernel (indicative on this machine). Nothing shows on the
/// terminal between the runs around the requests (spec §4.4 item 2): no listing, no redrawn
/// line, no bell.
pub fn completion_through_the_shells_system(shell: &Shell, backend: &PtyBackend) {
    let dialect = Dialect(shell.kind);
    let mut kernel = hermetic(shell, backend);
    let (prefix, full) = dialect.command_prefix();
    let ShellMessage::Hello { capabilities, .. } = kernel.hello.clone() else { unreachable!() };
    assert!(capabilities.iter().any(|c| c == "complete"), "{capabilities:?}");
    let before_requests = kernel.run(&dialect.echo("ck-before-completion"));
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
    if !matches!(shell.kind, ShellKind::Pwsh | ShellKind::WindowsPowerShell) {
        // A file name with a space, as the item that replaces the word (`replaced`): quoted as
        // the shell inserts it on Tab. fish's kernel (not adopted, K.md "M3-05") gives it as
        // `complete -C` prints it, unquoted: evidence only.
        std::fs::write(kernel.work.join("ck-file one.txt"), "").expect("file");
        let (reply, took) = kernel.request(&HostMessage::Complete {
            req: 5,
            before: "cat ck-fi".into(),
            after: String::new(),
        });
        eprintln!("{:?} file completion ({took:?}): {reply:?}", shell.kind);
        if matches!(shell.kind, ShellKind::Bash | ShellKind::Zsh) {
            let ShellMessage::Completions { replaced, items, .. } = reply else {
                panic!("{reply:?}")
            };
            assert_eq!(replaced, "ck-fi");
            assert_eq!(items, ["ck-file\\ one.txt"]);
        }
    }
    let after_requests = kernel.run(&dialect.echo("ck-after-completion"));
    let gap = between(&kernel, &before_requests, &after_requests);
    assert!(gap.trim().is_empty(), "visible between runs: {gap:?}");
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

/// Spec §4.8, `engine_full` "Completion": Ctrl-C while the kernel's completion code runs (the
/// host withdrawing a run held behind the completion) abandons the completion. The program the
/// completion function started gets the default SIGINT and ends (zsh's loop ignores SIGINT,
/// which a program would inherit: Tab on `scp host:` with a host that does not answer), the
/// kernel says `ready` without an answer, and it takes the next run and the next completion.
/// bash and zsh; others `SKIP`.
pub fn an_interrupt_abandons_a_slow_completion(shell: &Shell, backend: &PtyBackend) {
    // The slow program writes the marker itself, so it runs when Ctrl-C comes.
    let slow = "command sh -c ': > ck-slow-started; exec sleep 30'; : > ck-slow-ended";
    let define = match shell.kind {
        ShellKind::Bash if shell.relay.is_none() && !windows() => {
            format!("ck_slow() {{ {slow}; COMPREPLY=(ck-late); }}; complete -F ck_slow ck-slow")
        }
        ShellKind::Zsh => format!(
            "autoload -Uz compinit && compinit -D -i; _ck_slow() {{ {slow}; compadd ck-late }}; \
             compdef _ck_slow ck-slow"
        ),
        _ => {
            eprintln!("SKIP: {:?}: a slow completion is abandoned in bash and zsh", shell.kind);
            return;
        }
    };
    let mut kernel = hermetic(shell, backend);
    assert_eq!(kernel.run(&define).exit, Some(0));
    kernel.send(&HostMessage::Complete {
        req: 21,
        before: "ck-slow x".into(),
        after: String::new(),
    });
    wait_for_file(&kernel.work.join("ck-slow-started"), "the completion's program");
    let sent = Instant::now();
    kernel.pty.interrupt().expect("Ctrl-C");
    let reply = kernel.next_message(Duration::from_secs(20));
    let took = sent.elapsed();
    let went_on = kernel.work.join("ck-slow-ended").exists();
    eprintln!(
        "{:?} interrupted completion: {reply:?} after {took:?}; the function went on after its \
         program: {went_on}",
        shell.kind
    );
    // Abandoned: `ready` again without an answer (bash: the loop starts over; zsh: when the
    // interrupt reaches the kernel's own code), or no matches (zsh: compsys took the interrupt
    // itself and ended the completion function there).
    let abandoned = match &reply {
        Some(ShellMessage::Ready { .. }) => true,
        Some(ShellMessage::Completions { req: 21, items, .. }) => items.is_empty(),
        _ => false,
    };
    assert!(abandoned, "{reply:?}; terminal: {}", kernel.dump());
    assert!(took < Duration::from_secs(10), "the program ended on Ctrl-C: {took:?}");
    if shell.kind == ShellKind::Zsh {
        assert!(!went_on, "the completion function stopped at the interrupt");
    }
    let dialect = Dialect(shell.kind);
    assert_eq!(kernel.run(&dialect.echo("ck-after-abandon")).exit, Some(0));
    let (reply, _) = kernel.request(&HostMessage::Complete {
        req: 22,
        before: "ech".into(),
        after: String::new(),
    });
    let ShellMessage::Completions { req, items, .. } = reply else { panic!("{reply:?}") };
    assert_eq!(req, 22);
    assert!(items.iter().any(|item| item == "echo"), "{items:?}");
}

/// Spec §4.8: every run is in the shell's own history, and `add-history` adds a text without
/// running it.
pub fn history(shell: &Shell, backend: &PtyBackend) {
    let dialect = Dialect(shell.kind);
    let mut kernel = hermetic(shell, backend);
    let ran = dialect.echo("ck-ran-entry");
    kernel.run(&ran);
    let ShellMessage::Hello { capabilities, .. } = kernel.hello.clone() else { unreachable!() };
    let can_add = capabilities.iter().any(|c| c == "add-history");
    let added = dialect.echo("ck-added-entry");
    if can_add {
        kernel.send(&HostMessage::AddHistory { text: added.clone() });
    } else {
        // fish 3 (K.md): no way to add an entry without running it; the kernel does not offer it.
        eprintln!("{:?}: no `add-history` capability", shell.kind);
    }
    let tail = kernel.run(&dialect.history_tail(2));
    let text = tail.text();
    assert!(text.contains(&ran), "{text}");
    if can_add {
        assert!(text.contains(&added), "{text}");
    }
}

/// Spec §3.3, PowerShell: every run reaches PSReadLine's history file, which other terminals
/// read (their up-arrow), as PSReadLine itself would write it: a multi-line run with its
/// continuation backticks, an `add-history` text, no line the default handler keeps in memory
/// only (one that looks like it holds a secret), no repeated line under `HistoryNoDuplicates`.
/// The file is the test's own (`HistorySavePath` in the hermetic profile); no file of the
/// machine's user is touched. Other shells: nothing to check (their history is `history`).
pub fn psreadline_history_gets_every_run(shell: &Shell, backend: &PtyBackend) {
    if !matches!(shell.kind, ShellKind::Pwsh | ShellKind::WindowsPowerShell) {
        return;
    }
    let kind = shell.kind;
    let setup = move |home: &Path| {
        let profile = crate::harness::powershell_profile(kind, home);
        std::fs::create_dir_all(profile.parent().expect("a profile directory")).expect("dir");
        let file = home.join("ck-psreadline-history.txt");
        std::fs::write(
            &profile,
            format!(
                "if (Get-Module PSReadLine) {{ Set-PSReadLineOption -HistorySavePath '{}' -HistoryNoDuplicates }}\n",
                file.display()
            ),
        )
        .expect("profile");
    };
    let mut kernel =
        Kernel::start(shell, backend, &Options { setup: &setup, ..Options::default() });
    let loaded = kernel.run(
        "if (Get-Module PSReadLine) { 'ck-psrl=' + (Get-Module PSReadLine).Version } else { 'ck-psrl=absent' }",
    );
    let version = value_after(&loaded.text(), "ck-psrl=").expect("an answer");
    if version == "absent" {
        eprintln!("SKIP {kind:?}: PSReadLine is not loaded in this session");
        return;
    }
    let file = kernel.home().join("ck-psreadline-history.txt");
    if !psreadline_appends(&version) {
        // Another version: the runs stay in the session history only.
        kernel.run("Write-Output 'ck-hist-one'");
        assert!(!file.exists(), "PSReadLine {version}: nothing appended");
        return;
    }
    // PSReadLine 2.2 and later keep a line that looks like it holds a secret in memory only
    // (their default handler); older ones have no handler and save it.
    let handler = kernel.run(
        "if ((PSReadLine\\Get-PSReadLineOption).AddToHistoryHandler) { 'ck-handler-yes' } else { 'ck-handler-no' }",
    );
    let sensitive_saved = handler.text().contains("ck-handler-no");
    kernel.run("Write-Output 'ck-hist-one'");
    kernel.run("Write-Output 'ck-hist-one'");
    kernel.run("Write-Output 'ck-hist-two';\nWrite-Output 'ck-hist-three'");
    kernel.run("Write-Output 'ck-hist-password=x'");
    // Read before `add-history` is sent: it is not answered, so the kernel may write it to the
    // file at any time after the send.
    let content = std::fs::read_to_string(&file).unwrap_or_default().replace("\r\n", "\n");
    let lines: Vec<&str> = content.lines().collect();
    let mut expected = vec![
        "if (Get-Module PSReadLine) { 'ck-psrl=' + (Get-Module PSReadLine).Version } else { 'ck-psrl=absent' }",
        "if ((PSReadLine\\Get-PSReadLineOption).AddToHistoryHandler) { 'ck-handler-yes' } else { 'ck-handler-no' }",
        "Write-Output 'ck-hist-one'",
        "Write-Output 'ck-hist-two';`",
        "Write-Output 'ck-hist-three'",
    ];
    if sensitive_saved {
        expected.push("Write-Output 'ck-hist-password=x'");
    }
    assert_eq!(lines, expected, "{content:?}");
    // `add-history` is not answered: the file has it once a later run has been read.
    kernel.send(&HostMessage::AddHistory { text: "Write-Output 'ck-hist-added'".into() });
    kernel.run("Write-Output 'ck-hist-last'");
    let content = std::fs::read_to_string(&file).unwrap_or_default();
    assert!(content.contains("Write-Output 'ck-hist-added'"), "{content:?}");
    assert!(content.contains("Write-Output 'ck-hist-last'"), "{content:?}");
}

/// The value after `key` in `text`, up to the first character that is not a letter, digit,
/// dot, or underscore.
fn value_after(text: &str, key: &str) -> Option<String> {
    let at = text.find(key)? + key.len();
    let value: String = text[at..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '_')
        .collect();
    (!value.is_empty()).then_some(value)
}

/// Whether the kernel appends to the history file of this PSReadLine version (kernel.ps1:
/// the versions whose lock this suite compares with PSReadLine's own).
fn psreadline_appends(version: &str) -> bool {
    ["2.0.", "2.4."].iter().any(|minor| version.starts_with(minor))
}

/// Waits until `path` exists.
fn wait_for_file(path: &Path, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !path.exists() {
        assert!(Instant::now() < deadline, "{what}: {} did not appear", path.display());
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// K.md "History": the kernel appends to PSReadLine's history file only under PSReadLine's own
/// lock. Its name as PSReadLine computes it (test-only reflection on PSReadLine's private
/// `GetHistorySaveFileMutexName`) is the kernel's; while another process of the session holds
/// it, the kernel skips the line instead of writing beside PSReadLine, and the file stays
/// whole. The append is only for PSReadLine 2.0 and 2.4, the versions checked here; with
/// another one the file gets nothing. Builder only: the reflection over non-public members is
/// on script-block logging's suspicious list, so it never runs on a developer's machine.
pub fn psreadline_history_lock_is_psreadlines_own(shell: &Shell, backend: &PtyBackend) {
    if !matches!(shell.kind, ShellKind::Pwsh | ShellKind::WindowsPowerShell) {
        return;
    }
    if !crate::tools::builder_job() {
        eprintln!(
            "SKIP: PSReadLine's private lock name is read only in a builder's test job \
             (CK_REMOTE_BUILDER=1, CONSOLE_DEV_CACHE, the runner account)"
        );
        return;
    }
    let kind = shell.kind;
    let setup = move |home: &Path| {
        let profile = crate::harness::powershell_profile(kind, home);
        std::fs::create_dir_all(profile.parent().expect("a profile directory")).expect("dir");
        let file = home.join("ck-psreadline-history.txt");
        std::fs::write(
            &profile,
            format!(
                "if (Get-Module PSReadLine) {{ Set-PSReadLineOption -HistorySavePath '{}' }}\n",
                file.display()
            ),
        )
        .expect("profile");
        // Holds a mutex until a file appears (at most a minute).
        let holder = [
            "param([string]$Name, [string]$Dir)",
            "$m = [System.Threading.Mutex]::new($false, $Name)",
            "[void]$m.WaitOne()",
            "[System.IO.File]::WriteAllText([System.IO.Path]::Combine($Dir, 'held'), 'held')",
            "$release = [System.IO.Path]::Combine($Dir, 'release')",
            "$deadline = [DateTime]::UtcNow.AddSeconds(60)",
            "while (-not [System.IO.File]::Exists($release) -and [DateTime]::UtcNow -lt $deadline) { Start-Sleep -Milliseconds 50 }",
            "$m.ReleaseMutex()",
            "$m.Dispose()",
            "[System.IO.File]::WriteAllText([System.IO.Path]::Combine($Dir, 'released'), 'released')",
        ];
        std::fs::write(home.join("ck-holder.ps1"), holder.join("\n") + "\n").expect("holder");
    };
    let mut kernel =
        Kernel::start(shell, backend, &Options { setup: &setup, ..Options::default() });
    let version = kernel.run(
        "if (Get-Module PSReadLine) { 'ck-v=' + (Get-Module PSReadLine).Version } else { 'ck-v=none' }",
    );
    let version = value_after(&version.text(), "ck-v=").expect("an answer");
    if version == "none" {
        eprintln!("SKIP {kind:?}: PSReadLine is not loaded in this session");
        return;
    }
    eprintln!("MEASURE psreadline_version_{kind:?} {version}");
    let file = kernel.home().join("ck-psreadline-history.txt");
    let read =
        |file: &Path| std::fs::read_to_string(file).unwrap_or_default().replace("\r\n", "\n");
    let own = kernel.run(
        "$t = [Microsoft.PowerShell.PSConsoleReadLine]; $s = $t.GetField('_singleton', [Reflection.BindingFlags]'NonPublic,Static').GetValue($null); 'ck-own=' + $t.GetMethod('GetHistorySaveFileMutexName', [Reflection.BindingFlags]'NonPublic,Instance').Invoke($s, $null)",
    );
    let own = value_after(&own.text(), "ck-own=").expect("PSReadLine's own lock name");
    let ours = kernel.run(
        "'ck-ours=' + (& $global:__ConsoleKernel.HistoryMutexName ([Microsoft.PowerShell.PSConsoleReadLine]::GetOptions().HistorySavePath))",
    );
    let ours = value_after(&ours.text(), "ck-ours=").expect("the kernel's lock name");
    assert_eq!(ours, own, "PSReadLine {version}");
    assert!(own.starts_with("PSReadLineHistoryFile_"), "{own}");
    if !psreadline_appends(&version) {
        kernel.run("Write-Output 'ck-hist-unchecked'");
        assert!(!read(&file).contains("ck-hist-unchecked"), "PSReadLine {version}: no append");
        return;
    }

    // Another process of the session holds the lock: the kernel skips the line.
    let dir = kernel.home().join("ck-lock");
    std::fs::create_dir_all(&dir).expect("dir");
    let holder = kernel.home().join("ck-holder.ps1");
    kernel.run(&format!(
        "Start-Process -NoNewWindow -FilePath (Get-Process -Id $PID).Path -ArgumentList @('-NoLogo', '-NonInteractive', '-File', '\"{}\"', '{own}', '\"{}\"')",
        holder.display(),
        dir.display()
    ));
    wait_for_file(&dir.join("held"), "the lock is held");
    kernel.run("Write-Output 'ck-hist-while-held'");
    assert!(!read(&file).contains("ck-hist-while-held"), "skipped while held: {:?}", read(&file));
    std::fs::write(dir.join("release"), "release").expect("release");
    wait_for_file(&dir.join("released"), "the lock is released");
    kernel.run("Write-Output 'ck-hist-after'");
    let content = read(&file);
    assert!(content.contains("Write-Output 'ck-hist-after'"), "{content:?}");
    // Every line is a whole command the kernel ran.
    for line in content.lines() {
        assert!(
            line.starts_with("if (Get-Module")
                || line.starts_with("$t = ")
                || line.starts_with("'ck-ours=")
                || line.starts_with("Start-Process ")
                || line == "Write-Output 'ck-hist-after'",
            "{line:?} in {content:?}"
        );
    }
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
    if shell.kind == ShellKind::Fish {
        // Known gap (K.md): fish cannot make the inherited descriptors close-on-exec, so the
        // program holds both pipes. Pinned so that a fix is seen.
        assert!(!ended && !no_reader, "fish's programs no longer hold the channel: update K.md");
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
///   inherited numbers, and the kernel's own copies (close-on-exec, at numbers only zsh knows:
///   `$__ck_in`, `$__ck_out`), told to probes started from a compsys completion function, a
///   command substitution, a background job, and the run. **fish:** the known gap that keeps
///   fish's kernel from being adopted (K.md "M3-05":
///   fish cannot make the inherited descriptors close-on-exec, and a `begin … end N<&- M>&-`
///   block does not reach command substitutions or the handlers fish calls), so both programs
///   reach them.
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
                     _ck_probe_complete() {{ CK_PROBE='completion;;{go}' '{exe}' {args} >/dev/tty 2>&1 & COMPREPLY=(ck-x); }}\n\
                     complete -F _ck_probe_complete ck-probecmd\n"
                ),
            ),
            ShellKind::Cmd => unreachable!("{FULL_ONLY}"),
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
    // The PowerShell profile probe knows the inherited names (it read the variable); on
    // Windows it learns the rebound ones from the go file, the other probes learn all of them.
    let go_names = match (powershell, windows()) {
        (true, true) => names[2..].join(","),
        (true, false) => String::new(),
        _ => names.join(","),
    };
    if powershell && windows() {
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
    if shell.kind == ShellKind::Zsh {
        // The kernel's own copies of the channel, at the numbers zsh holds them (`$__ck_in`,
        // `$__ck_out`), expanded where each probe starts: a compsys completion function, a
        // command substitution, a background job.
        let live = "$__ck_in,$__ck_out";
        let define = format!(
            "autoload -Uz compinit && compinit -D -i; \
             _ck_probe_complete() {{ CK_PROBE=\"completion;{live}\" '{exe}' {args} >/dev/tty 2>&1 &!; compadd ck-x }}; \
             compdef _ck_probe_complete ck-probecmd"
        );
        assert_eq!(kernel.run(&define).exit, Some(0));
        let (_, _) = kernel.request(&HostMessage::Complete {
            req: 78,
            before: "ck-probecmd x".into(),
            after: String::new(),
        });
        let completion = report(&kernel, "completion");
        let subst =
            kernel.run(&format!("print -r -- \"$(CK_PROBE=\"subst;{live}\" '{exe}' {args})\""));
        let subst_text = subst.text();
        let subst_line = subst_text
            .find("CKPROBE subst")
            .and_then(|at| subst_text[at..].lines().next())
            .unwrap_or_else(|| panic!("no report from the substitution's probe: {subst_text}"))
            .to_owned();
        assert_eq!(
            kernel.run(&format!("CK_PROBE=\"background;{live}\" '{exe}' {args} &!")).exit,
            Some(0)
        );
        let background = report(&kernel, "background");
        eprintln!("zsh's own copies:\n  {completion}\n  {subst_line}\n  {background}");
        hook_lines.extend([completion, subst_line, background]);
    }
    for line in &hook_lines {
        let states: Vec<&str> = line.split(' ').skip(2).collect();
        assert!(!states.is_empty() && states.iter().all(|s| *s == "absent"), "{line}");
        if shell.kind == ShellKind::Zsh && !line.contains(" hook ") {
            assert_eq!(states.len(), 2, "both of zsh's own copies were probed: {line}");
        }
    }
    let all = names.join(",");
    let run = kernel.run(&match shell.kind {
        ShellKind::Pwsh | ShellKind::WindowsPowerShell => {
            format!("$env:CK_PROBE = 'run;{all}'; & '{exe}' {args}; Remove-Item Env:CK_PROBE")
        }
        ShellKind::Fish => format!("env CK_PROBE='run;{all}' '{exe}' {args}"),
        ShellKind::Bash => format!("CK_PROBE='run;{all}' '{exe}' {args}"),
        // And zsh's own copies.
        ShellKind::Zsh => format!("CK_PROBE=\"run;{all},$__ck_in,$__ck_out\" '{exe}' {args}"),
        ShellKind::Cmd => unreachable!("{FULL_ONLY}"),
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
        ShellKind::Pwsh | ShellKind::WindowsPowerShell if windows() => {
            assert_eq!(profile, ["dead", "dead", "absent", "absent"]);
            assert_eq!(run, ["absent"; 4]);
        }
        ShellKind::Pwsh | ShellKind::WindowsPowerShell => {
            // POSIX has no rebind: a program the profile started (before the kernel ran) keeps
            // the inherited descriptors. Known gap (K.md), pinned so that a fix is seen. The
            // kernel's own copies are close-on-exec, so a run's programs get nothing.
            assert_eq!(profile, ["live", "live"]);
            assert_eq!(run, ["absent", "absent"]);
        }
        ShellKind::Fish => {
            // Known gap (K.md), pinned so that a fix is seen.
            assert_eq!(&profile[..2], ["live", "live"]);
            assert_eq!(&run[..2], ["live", "live"]);
        }
        ShellKind::Bash | ShellKind::Zsh => {
            assert!(profile.iter().all(|s| s == "absent"), "{profile:?}");
            assert!(run.iter().all(|s| s == "absent"), "{run:?}");
            if shell.kind == ShellKind::Zsh {
                assert_eq!(run.len(), names.len() + 2, "zsh's own copies too: {run:?}");
            }
        }
        ShellKind::Cmd => unreachable!("{FULL_ONLY}"),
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
    // Empty text reports 0 also right after a failed run (bash had reported the failure).
    assert_eq!(kernel.run(&dialect.native_exit(3)).exit, Some(3));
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
    // Round 6: a trailing `&&` (POSIX shells; Windows PowerShell has no `&&`).
    if !matches!(shell.kind, ShellKind::Pwsh | ShellKind::WindowsPowerShell) {
        let and = kernel.run("echo ck-incomplete-and &&");
        assert!(matches!(and.exit, Some(code) if code != 0), "{:?}: {}", and.exit, and.text());
        assert!(!and.text().contains("ck-incomplete-and"), "it ran: {}", and.text());
    }
    // Round 6: an unterminated here-document (PowerShell: here-string; fish has none).
    let heredoc = match shell.kind {
        ShellKind::Pwsh | ShellKind::WindowsPowerShell => {
            Some("Write-Output @'\nck-incomplete-heredoc")
        }
        ShellKind::Bash | ShellKind::Zsh => Some("cat <<CKEOF\nck-incomplete-heredoc"),
        ShellKind::Fish | ShellKind::Cmd => None,
    };
    if let Some(text) = heredoc {
        let run = kernel.run(text);
        eprintln!(
            "{:?} unterminated here-document: exit {:?}, output {:?}",
            shell.kind,
            run.exit,
            run.text().trim()
        );
        if shell.kind == ShellKind::Bash {
            // bash's eval reads an unterminated here-document to the end of the text (with a
            // warning) and runs it; typed at a prompt bash would wait for the delimiter (K.md).
            // Nothing of the kernel's own may end up in it.
            assert_eq!(run.exit, Some(0), "{}", run.text());
            assert!(run.text().contains("ck-incomplete-heredoc"), "{}", run.text());
            assert!(!run.text().contains("__ck"), "{}", run.text());
        } else {
            assert!(matches!(run.exit, Some(code) if code != 0), "{:?}: {}", run.exit, run.text());
            assert!(!run.text().contains("ck-incomplete-heredoc"), "it ran: {}", run.text());
        }
    }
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
                // Through a file and Get-FileHash: the hashing classes' namespace is among the
                // words PowerShell's script-block logging reports as suspicious.
                "$ckH = (Microsoft.PowerShell.Core\\Get-History -Count 1).CommandLine; \
                 $ckF = Join-Path $HOME 'ck-hash.txt'; \
                 [IO.File]::WriteAllText($ckF, $ckH, [Text.UTF8Encoding]::new($false)); \
                 (Get-FileHash -Algorithm SHA256 -LiteralPath $ckF).Hash.ToLowerInvariant()"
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
        match (windows(), backend.is_degraded()) {
            (true, true) => "Windows (in-box ConPTY)",
            (true, false) => "Windows (pinned ConPTY)",
            _ => std::env::consts::OS,
        },
        samples.len(),
        at(0.5),
        at(0.95),
        samples[samples.len() - 1]
    );
}

/// Starts `shell` with `files` (paths relative to the hermetic home, and their text) written
/// into its home first.
fn with_files(shell: &Shell, backend: &PtyBackend, files: &[(String, String)]) -> Kernel {
    let setup = |home: &Path| {
        for (relative, text) in files {
            let path = home.join(relative);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            std::fs::write(path, text).expect("startup file");
        }
    };
    Kernel::start(shell, backend, &Options { setup: &setup, ..Options::default() })
}

/// What the terminal shows between the end of `first` and the start of `second`, without VT
/// sequences: nothing, when the kernel draws no prompt and the hooks' output stays in runs.
fn between(kernel: &Kernel, first: &Finished, second: &Finished) -> String {
    let all = kernel.bytes();
    visible(&all[first.output_to..second.started.output_from])
}

/// The prompt the kernel renders for `render-prompt`, if it can.
fn rendered_prompt(kernel: &Kernel) -> Option<String> {
    let ShellMessage::Hello { capabilities, .. } = kernel.hello.clone() else { unreachable!() };
    if !capabilities.iter().any(|c| c == "render-prompt") {
        return None;
    }
    let (reply, _) = kernel.request(&HostMessage::RenderPrompt { req: 41 });
    let ShellMessage::Prompt { req: 41, text } = reply else { panic!("{reply:?}") };
    Some(text)
}

/// Review items 5 and 7: what the user's own hooks print around a run (bash
/// `PROMPT_COMMAND`, zsh `preexec`/`precmd`, fish `fish_preexec`/`fish_postexec`) lands
/// between the run's markers, in order, and nothing shows between runs.
pub fn user_hook_output_belongs_to_the_run(shell: &Shell, backend: &PtyBackend) {
    let (file, text, before) = match shell.kind {
        ShellKind::Bash => {
            (".bashrc", "ck_pc() { echo ck-hook-after; }\nPROMPT_COMMAND=ck_pc\n", false)
        }
        ShellKind::Zsh => (
            ".zshrc",
            "ck_pre() { echo ck-hook-before; }\nck_post() { echo ck-hook-after; }\n\
             preexec_functions+=(ck_pre)\nprecmd_functions+=(ck_post)\n",
            true,
        ),
        ShellKind::Fish => (
            ".config/fish/config.fish",
            "function ck_pre --on-event fish_preexec; echo ck-hook-before; end\n\
             function ck_post --on-event fish_postexec; echo ck-hook-after; end\n",
            true,
        ),
        ShellKind::Pwsh | ShellKind::WindowsPowerShell | ShellKind::Cmd => {
            eprintln!("SKIP: {:?} has no prompt hooks of its own", shell.kind);
            return;
        }
    };
    let dialect = Dialect(shell.kind);
    let mut kernel = with_files(shell, backend, &[(file.into(), text.into())]);
    let first = kernel.run(&dialect.echo("ck-body"));
    let second = kernel.run(&dialect.echo("ck-body-2"));
    for run in [&first, &second] {
        let text = run.text();
        let body = text.find("ck-body").unwrap_or_else(|| panic!("{text:?}"));
        let after = text.find("ck-hook-after").unwrap_or_else(|| panic!("no after-hook: {text:?}"));
        assert!(body < after, "{text:?}");
        if before {
            let pre =
                text.find("ck-hook-before").unwrap_or_else(|| panic!("no before-hook: {text:?}"));
            assert!(pre < body, "{text:?}");
        }
    }
    let gap = between(&kernel, &first, &second);
    assert!(gap.trim().is_empty(), "visible between runs: {gap:?}");
    if shell.kind == ShellKind::Zsh {
        // Round 6: a run hooks zle-line-finish through add-zle-hook-widget, whose dispatcher
        // wraps the widget it found (the kernel's); the kernel's widget then calls the
        // dispatcher, which calls the kernel's widget again. Once per call, and runs go on.
        let hooked = kernel.run(
            "autoload -Uz add-zle-hook-widget; ck_finish() { :; }; add-zle-hook-widget line-finish ck_finish",
        );
        assert_eq!(hooked.exit, Some(0), "{}", hooked.text());
        for word in ["ck-after-hook-widget", "ck-again-hook-widget"] {
            assert_contains(&kernel.run(&dialect.echo(word)), word);
        }
        assert_contains(&kernel.run("!!"), "ck-again-hook-widget");
    }
}

/// Review item 6: a run that sets the prompt (a theme's init does) never makes the prompt
/// appear between later runs; `render-prompt` gives the new one.
pub fn a_run_that_sets_the_prompt(shell: &Shell, backend: &PtyBackend) {
    let dialect = Dialect(shell.kind);
    let set = match shell.kind {
        ShellKind::Pwsh | ShellKind::WindowsPowerShell => {
            "function global:prompt { 'CKRUNPROMPT> ' }"
        }
        ShellKind::Bash => "PS1='CKRUNPROMPT$ '",
        ShellKind::Zsh => "PS1='CKRUNPROMPT%# '",
        ShellKind::Fish => "function fish_prompt; echo -n 'CKRUNPROMPT> '; end",
        ShellKind::Cmd => unreachable!("{FULL_ONLY}"),
    };
    let mut kernel = hermetic(shell, backend);
    kernel.run(set);
    let first = kernel.run(&dialect.echo("ck-a"));
    let second = kernel.run(&dialect.echo("ck-b"));
    let all = kernel.bytes();
    let later = visible(&all[first.started.output_from..]);
    assert!(!later.contains("CKRUNPROMPT"), "the run's prompt was drawn: {}", kernel.dump());
    assert_contains(&second, "ck-b");
    if let Some(prompt) = rendered_prompt(&kernel) {
        assert!(prompt.contains("CKRUNPROMPT"), "{prompt:?}");
    }
}

/// Review item 1: bash-preexec (0.7.0, pinned) sees every run's text in `preexec` and its
/// status in `precmd`, and a run sees the previous run's `$?`. Builder only (download).
pub fn bash_preexec_sees_each_run(shell: &Shell, backend: &PtyBackend) {
    if shell.kind != ShellKind::Bash {
        eprintln!("SKIP: bash-preexec is for bash");
        return;
    }
    if shell.relay.is_some() {
        // Seen on the EC2 Windows builder: precmd runs, preexec never does. bash-preexec skips
        // preexec when standard output is not a terminal (`[[ ! -t 1 ]]`), which is what
        // MSYS2 bash reports for the ConPTY there; Git Bash runs at Prompt level anyway.
        eprintln!("SKIP: bash-preexec under MSYS2 (no terminal on standard output)");
        return;
    }
    let Some(script) = crate::tools::bash_preexec() else { return };
    let rc = format!(
        "source '{}'\npreexec() {{ echo \"ck-preexec:[$1]\"; }}\nprecmd() {{ echo \"ck-precmd:$?\"; }}\n",
        script.display()
    );
    let mut kernel = with_files(shell, backend, &[(".bashrc".into(), rc)]);
    let one = kernel.run("echo ck-one");
    assert_contains(&one, "ck-preexec:[echo ck-one]");
    assert_contains(&one, "ck-precmd:0");
    let failed = kernel.run("false");
    assert_eq!(failed.exit, Some(1));
    assert_contains(&failed, "ck-preexec:[false]");
    assert_contains(&failed, "ck-precmd:1");
    let status = kernel.run("echo \"ck-status:$?\"");
    assert_contains(&status, "ck-status:1");
    assert_contains(&status, "ck-preexec:[echo \"ck-status:$?\"]");
    let gap = between(&kernel, &failed, &status);
    assert!(gap.trim().is_empty(), "visible between runs: {gap:?}");
}

/// Spec §19.2 Spike K, representative configurations: a prompt framework in the test's own
/// home, as most users have one: starship (bash, fish, PowerShell on Linux), oh-my-zsh with its
/// default theme and the git plugin (zsh), oh-my-posh with PSReadLine options (PowerShell on
/// Windows). Runs, statuses, nothing visible between runs, the framework's prompt from
/// `render-prompt`, completion. Builder only (downloads).
pub fn prompt_frameworks(shell: &Shell, backend: &PtyBackend) {
    let dialect = Dialect(shell.kind);
    let powershell = matches!(shell.kind, ShellKind::Pwsh | ShellKind::WindowsPowerShell);
    if windows() && !powershell {
        eprintln!("SKIP: the pinned frameworks for POSIX shells are Linux builds");
        return;
    }
    let (files, symbol): (Vec<(String, String)>, &str) = match shell.kind {
        ShellKind::Bash => {
            let Some(starship) = crate::tools::starship() else { return };
            (
                vec![(
                    ".bashrc".into(),
                    format!("eval \"$('{}' init bash)\"\n", starship.display()),
                )],
                "\u{276f}",
            )
        }
        ShellKind::Fish => {
            let Some(starship) = crate::tools::starship() else { return };
            (
                vec![(
                    ".config/fish/config.fish".into(),
                    format!("'{}' init fish | source\n", starship.display()),
                )],
                "\u{276f}",
            )
        }
        ShellKind::Zsh => {
            let Some(omz) = crate::tools::oh_my_zsh() else { return };
            (
                vec![(
                    ".zshrc".into(),
                    format!(
                        "export ZSH='{}'\nZSH_THEME=robbyrussell\nplugins=(git)\nDISABLE_AUTO_UPDATE=true\n\
                         zstyle ':omz:update' mode disabled\nsource \"$ZSH/oh-my-zsh.sh\"\n",
                        omz.display()
                    ),
                )],
                "\u{279c}",
            )
        }
        ShellKind::Pwsh if !windows() => {
            let Some(starship) = crate::tools::starship() else { return };
            (
                vec![(
                    ".config/powershell/Microsoft.PowerShell_profile.ps1".into(),
                    format!(
                        "Invoke-Expression (& '{}' init powershell --print-full-init | Out-String)\n",
                        starship.display()
                    ),
                )],
                "\u{276f}",
            )
        }
        _ => {
            let Some(posh) = crate::tools::oh_my_posh() else { return };
            let init = if shell.kind == ShellKind::Pwsh { "pwsh" } else { "powershell" };
            let profile = crate::harness::powershell_profile(shell.kind, Path::new(""));
            (
                vec![(
                    profile.display().to_string(),
                    format!(
                        "& '{}' init {init} | Invoke-Expression\n\
                         Set-PSReadLineOption -EditMode Vi -BellStyle None\n\
                         try {{ Set-PSReadLineOption -PredictionSource History }} catch {{ }}\n\
                         Set-PSReadLineKeyHandler -Key Tab -Function MenuComplete\n",
                        posh.display()
                    ),
                )],
                "",
            )
        }
    };
    let mut kernel = with_files(shell, backend, &files);
    eprintln!("{:?} start-up output: {:?}", shell.kind, visible(&kernel.startup));
    let first = kernel.run(&dialect.echo("ck-framework"));
    assert_contains(&first, "ck-framework");
    assert_eq!(first.exit, Some(0));
    let first = if matches!(shell.kind, ShellKind::Bash | ShellKind::Zsh) {
        // History expansion runs as typed (oh-my-zsh turns HIST_VERIFY on, which would put
        // the expanded line back into the editor instead of running it).
        let again = kernel.run("!!");
        assert_eq!(again.exit, Some(0), "{}", printable(&again.output));
        assert_contains(&again, "ck-framework");
        again
    } else {
        first
    };
    let failing = kernel.run(&dialect.native_exit(3));
    assert_eq!(failing.exit, Some(3), "{}", printable(&failing.output));
    let third = kernel.run(&dialect.echo("ck-framework-2"));
    assert_contains(&third, "ck-framework-2");
    for (a, b) in [(&first, &failing), (&failing, &third)] {
        let gap = between(&kernel, a, b);
        assert!(gap.trim().is_empty(), "visible between runs: {gap:?}");
    }
    let prompt = rendered_prompt(&kernel);
    eprintln!("{:?} framework prompt: {prompt:?}", shell.kind);
    if let Some(prompt) = prompt {
        assert!(!visible(prompt.as_bytes()).trim().is_empty(), "empty prompt");
        assert!(prompt.contains(symbol), "{prompt:?}");
    }
    if powershell || matches!(shell.kind, ShellKind::Bash | ShellKind::Zsh | ShellKind::Fish) {
        let (prefix, full) = dialect.command_prefix();
        let (reply, took) = kernel.request(&HostMessage::Complete {
            req: 61,
            before: prefix.into(),
            after: String::new(),
        });
        let ShellMessage::Completions { items, .. } = reply else { panic!("{reply:?}") };
        eprintln!("{:?} completion with the framework: {took:?}", shell.kind);
        assert!(items.iter().any(|item| item == full), "{full} not in {items:?}");
    }
    if shell.kind == ShellKind::Zsh {
        // A completion function of zsh's own distribution, loaded by the framework's compinit.
        let (reply, took) = kernel.request(&HostMessage::Complete {
            req: 62,
            before: "git chec".into(),
            after: String::new(),
        });
        let ShellMessage::Completions { replaced, items, .. } = reply else { panic!("{reply:?}") };
        eprintln!("zsh `git chec` with oh-my-zsh ({took:?}): {replaced:?} {items:?}");
        assert_eq!(replaced, "chec");
        assert!(items.iter().any(|item| item == "checkout"), "{items:?}");
    }
}

/// Spec §19.2 Spike K, representative configurations: a heavy, strict bash configuration
/// (Ubuntu's skeleton `.bashrc`, bash-completion, 300 aliases and functions, `set -o vi`,
/// `HISTCONTROL=ignoreboth`, `histchars` unset, and `set -u` last). Review item 2: an unbound
/// variable in a run ends only that run.
pub fn heavy_and_strict_bash_configuration(shell: &Shell, backend: &PtyBackend) {
    if shell.kind != ShellKind::Bash {
        eprintln!("SKIP: a bash configuration");
        return;
    }
    let mut rc = String::new();
    if let Ok(skeleton) = std::fs::read_to_string("/etc/skel/.bashrc") {
        rc.push_str(&skeleton);
        rc.push('\n');
    }
    rc.push_str(
        "if [ -f /usr/share/bash-completion/bash_completion ]; then . /usr/share/bash-completion/bash_completion; fi\n",
    );
    for i in 0..150 {
        rc.push_str(&format!(
            "alias ck-alias-{i}='echo alias-{i}'\nck_fn_{i}() {{ echo fn-{i}; }}\n"
        ));
    }
    rc.push_str("set -o vi\nshopt -s histappend checkwinsize\nHISTCONTROL=ignoreboth\nunset histchars\nset -u\n");
    let started = Instant::now();
    let mut kernel = with_files(shell, backend, &[(".bashrc".into(), rc)]);
    eprintln!("heavy .bashrc: hello after {:?}", started.elapsed());
    assert_contains(&kernel.run("echo ck-heavy"), "ck-heavy");
    assert_contains(&kernel.run("ck-alias-149"), "alias-149");
    let unbound = kernel.run("echo \"$ck_not_set_anywhere\"");
    assert!(
        matches!(unbound.exit, Some(code) if code != 0),
        "{:?} {}",
        unbound.exit,
        unbound.text()
    );
    assert!(unbound.text().contains("unbound variable"), "{}", unbound.text());
    assert_contains(&kernel.run("echo ck-after-unbound"), "ck-after-unbound");
    assert_eq!(kernel.run("false").exit, Some(1));
    assert_contains(&kernel.run("echo \"ck-status:$?\""), "ck-status:1");
    let (reply, _) = kernel.request(&HostMessage::Complete {
        req: 71,
        before: "ech".into(),
        after: String::new(),
    });
    let ShellMessage::Completions { items, .. } = reply else { panic!("{reply:?}") };
    assert!(items.iter().any(|item| item == "echo"), "{items:?}");
    assert!(
        kernel
            .run("echo $- | grep -q u && echo ck-nounset-kept")
            .text()
            .contains("ck-nounset-kept")
    );
    // Review item 2: under errexit a run with a non-zero status that errexit ignores (`!`)
    // must not make the next run end the shell (the kernel set `$?` with a failing command).
    assert_eq!(kernel.run("set -e").exit, Some(0));
    assert_eq!(kernel.run("! true").exit, Some(1));
    assert_contains(&kernel.run("echo ck-after-errexit"), "ck-after-errexit");
    assert_eq!(kernel.run("set +e").exit, Some(0));
    // Review item 8: a hook that evaluates a saved PROMPT_COMMAND (the kernel's loop in it) at
    // the top level: the loop's text does nothing there, and the session goes on.
    kernel.run("ck_saved=$PROMPT_COMMAND; PROMPT_COMMAND='eval \"$ck_saved\"'");
    assert_contains(&kernel.run("echo ck-after-nested"), "ck-after-nested");
    assert_contains(&kernel.run("echo ck-still-here"), "ck-still-here");
}

/// Spec §4.4 item 9, §19.2 Spike K: both PowerShells start the kernel and run under the
/// strictest execution policies, `Restricted` and `AllSigned`, with an unsigned profile that
/// the policy refuses. Builder only: the test gives its own PowerShell a stricter process-scope
/// policy, which COMMON.md forbids on the human's machine; the builder is disposable.
pub fn execution_policies(shell: &Shell, backend: &PtyBackend) {
    if !matches!(shell.kind, ShellKind::Pwsh | ShellKind::WindowsPowerShell) || !windows() {
        eprintln!("SKIP: execution policies apply to PowerShell on Windows");
        return;
    }
    if !crate::tools::builder() {
        eprintln!("SKIP: a stricter policy is set only on a builder (CK_REMOTE_BUILDER=1)");
        return;
    }
    let dialect = Dialect(shell.kind);
    let policies: [(&str, Vec<(String, String)>); 2] = [
        ("Restricted", vec![("PSExecutionPolicyPreference".into(), "Restricted".into())]),
        ("AllSigned", vec![("PSExecutionPolicyPreference".into(), "AllSigned".into())]),
    ];
    for (policy, env) in policies {
        let setup = |home: &Path| dialect.write_startup_file(home);
        let options = Options { setup: &setup, env, ..Options::default() };
        let mut kernel = match Kernel::try_start(shell, backend, &options, START_TIMEOUT) {
            Ok(kernel) => kernel,
            Err(terminal) if shell.kind == ShellKind::Pwsh && policy == "AllSigned" => {
                // Known gap (K.md), seen on an EC2 builder: PowerShell 7 under AllSigned stops
                // at start-up to ask whether to trust the publisher of its own PSReadLine format
                // file (Microsoft, not in the user's trusted publishers), so the kernel never
                // runs. Pinned so that a change is seen.
                eprintln!("Pwsh under AllSigned (known gap): {terminal}");
                assert!(terminal.contains("untrusted publisher"), "{terminal}");
                continue;
            }
            Err(terminal) => {
                panic!("no hello from {:?} under {policy}. Terminal: {terminal}", shell.kind)
            }
        };
        let startup = visible(&kernel.startup);
        eprintln!("{:?} under {policy}: start-up output {startup:?}", shell.kind);
        assert!(!startup.contains("ck-startup-output"), "the profile ran under {policy}");
        assert_contains(&kernel.run("Get-ExecutionPolicy"), policy);
        assert_contains(&kernel.run("Write-Output 'ck-policy-ok'"), "ck-policy-ok");
        assert_eq!(kernel.run(&dialect.native_exit(3)).exit, Some(3));
        let (reply, _) =
            kernel.request(&HostMessage::IsComplete { req: 81, text: "if (1) {".into() });
        assert_eq!(reply, ShellMessage::Completeness { req: 81, state: Completeness::Incomplete });
        let (reply, _) = kernel.request(&HostMessage::Complete {
            req: 82,
            before: "Get-ChildI".into(),
            after: String::new(),
        });
        let ShellMessage::Completions { items, .. } = reply else { panic!("{reply:?}") };
        assert!(items.iter().any(|item| item == "Get-ChildItem"), "{items:?}");
    }
}

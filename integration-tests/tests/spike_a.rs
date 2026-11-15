//! Spike A: block-first shell correctness through the session runtime (spec §14.3 Spike A,
//! and the first half of Spike E part 1; WP M1-21).
//!
//! One test per row `build::shell::case`: every ConPTY build this machine has (pinned and
//! in-box on Windows; the POSIX pseudoterminal elsewhere), every shell of the spike (rows for
//! shells that are not installed exist and print `SKIP: not installed`), and every case of
//! the brief, each asserted on the block document. A failing case fails its test, with the
//! evidence (failed checks, the document, the end of the byte stream) in the output and in
//! the result document below the temporary directory (`console-spike-a/<run>/spike-a.md`;
//! `console-spike-a/latest.txt` names the latest). The suite never writes into the repository.
//!
//! **Opt-in.** Without `SPIKE_A_RUN=1` every row prints `SKIP: Spike A is opt-in` and passes
//! (`console_integration_tests::spike::opted_in_here`). Run it with
//! `SPIKE_A_RUN=1 scripts/cargo-slot nextest run -p console-integration-tests --test spike_a
//! --no-fail-fast --test-threads 2` (about 16 minutes).
//!
//! Rules the suite keeps (COMMON.md, "The machine is in use by a person"):
//!
//! * Every shell is started by the session runtime in a pseudoterminal (no window), in a
//!   hermetic home, with the launch line of its detected profile and the integration the
//!   runtime injects; nothing is retried in another form. A launch refused with "access
//!   denied" is recorded, and every later row of that shell in the run is `SKIP` without
//!   starting it again.
//! * No session inherits `PSExecutionPolicyPreference`: PowerShell rows run under the
//!   machine's own execution policy (checked in every row; the `p_policy` rows record it).
//! * At most two sessions run at a time across all test processes; each row has its own time
//!   limit (30 s unless the case needs more), and every wait is event-driven.
//! * Each session is ended through the runtime; the row then proves through the handle taken
//!   at the spawn that the started program is gone and that its Job Object was empty.

#[path = "spike_a/cases.rs"]
mod cases;
#[path = "spike_a/ctx.rs"]
mod ctx;

use std::time::{Duration, Instant};

use console_integration_tests::spike::fixture::{Build, Live, Options, StartError};
use console_integration_tests::spike::report::{self, Header, RowResult, Verdict};
use console_integration_tests::spike::runner::{self, RowSpec};
use console_integration_tests::spike::shells::{Machine, Shell};
use console_integration_tests::spike::stream;
use console_mux::session::{IntegrationLevel, SessionVerification};

use ctx::{Ctx, Dialect, Level, Step};

/// What a row needs besides its shell.
#[derive(Clone, Copy)]
enum Needs {
    Nothing,
    /// A program, by file name.
    Tool(&'static str),
    /// `printf` for cmd only (cmd has no way to write an escape byte itself).
    PrintfForCmd,
    /// The inner shell of a nested case.
    Inner(fn(Shell) -> Shell),
}

/// One case of the table.
struct Case {
    name: &'static str,
    what: &'static str,
    run: fn(&mut Ctx) -> Step,
    needs: Needs,
    limit: Duration,
    /// Whether the shell has this case.
    applies: fn(Shell) -> bool,
    integrated: bool,
}

const LIMIT: Duration = Duration::from_secs(30);
const LONG: Duration = Duration::from_secs(45);

fn all(_: Shell) -> bool {
    true
}

fn powershell_only(shell: Shell) -> bool {
    matches!(shell, Shell::Pwsh | Shell::WindowsPowerShell)
}

fn windows_only(_: Shell) -> bool {
    cfg!(windows)
}

fn nested(ctx: &mut Ctx) -> Step {
    cases::g_nested(ctx, cases::nested_inner(ctx.shell))
}

fn nested_cmd(ctx: &mut Ctx) -> Step {
    cases::g_nested(ctx, Shell::Cmd)
}

fn inner_cmd(_: Shell) -> Shell {
    Shell::Cmd
}

const CASES: &[Case] = &[
    Case {
        name: "a_boundaries",
        what: "Three commands: prompt, command, and output blocks in order (P C P C P C P); command text, exit 0, and trust per the shell's level (§5.4 table, rule 2; ADR-021 §2); working directory with that trust.",
        run: cases::a_boundaries,
        needs: Needs::Nothing,
        limit: LIMIT,
        applies: all,
        integrated: true,
    },
    Case {
        name: "b_exit_status",
        what: "Exit 0, 1, a large code (255 POSIX, 70000 Windows), command not found; cmd: exit unknown, unverified (§5.4 table, rule 6).",
        run: cases::b_exit_status,
        needs: Needs::Nothing,
        limit: LIMIT,
        applies: all,
        integrated: true,
    },
    Case {
        name: "c_no_newline",
        what: "Output without a trailing newline stays in its block (ends_without_newline for full integration) and the next prompt is a block of its own; empty output gives an empty output region (§5.5 item 3, Scenario F).",
        run: cases::c_no_newline,
        needs: Needs::Nothing,
        limit: LIMIT,
        applies: all,
        integrated: true,
    },
    Case {
        name: "d_redraw",
        what: "A progress display rewritten 50 times with cursor-up: one block, final content once, nothing in a neighbour (§5.5 items 1-2).",
        run: cases::d_redraw,
        needs: Needs::PrintfForCmd,
        limit: LIMIT,
        applies: all,
        integrated: true,
    },
    Case {
        name: "e_clear",
        what: "clear / Clear-Host / cls: no block removed, earlier output kept, ScrollBlockToTop for the block after the clear (§5.5 item 4, ADR-021 §3, Scenario M).",
        run: cases::e_clear,
        needs: Needs::Nothing,
        limit: LIMIT,
        applies: all,
        integrated: true,
    },
    Case {
        name: "f_background",
        what: "Background output arriving at the next prompt: present once, not in the finished block that started it, in a prompt or between-commands block (prompt level: the open command's region), and the next command's output starts with its own (prompt level: after what arrived while the shell waited, kept in place, and the echo) (§5.3, §5.5 item 5, ADR-021 §2).",
        run: cases::f_background,
        needs: Needs::Nothing,
        limit: LIMIT,
        applies: all,
        integrated: true,
    },
    Case {
        name: "g_nested",
        what: "A nested shell (PowerShell: bash; bash: pwsh; cmd: Windows PowerShell) printing open-channel prompt markers: the outer command stays one finished block, only one outer prompt follows (prompt level: with the command block its input start opened, active, empty, with the cursor in its region), inner blocks nest below it and are unverified (§5.4 rules 2-3, ADR-021 §1-2).",
        run: nested,
        needs: Needs::Inner(cases::nested_inner),
        limit: LONG,
        applies: all,
        integrated: true,
    },
    Case {
        name: "g_nested_cmd",
        what: "As g_nested with cmd as the inner shell (PROMPT with OSC 133 and no aid).",
        run: nested_cmd,
        needs: Needs::Inner(inner_cmd),
        limit: LONG,
        applies: windows_only,
        integrated: true,
    },
    Case {
        name: "h_vim",
        what: "vim (nvim if installed) opened and quit with typed keys: alt-screen context naming the command while it runs, none afterwards, closed blocks unchanged, exit 0 (§5.7).",
        run: cases::h_vim,
        needs: Needs::Tool("vim"),
        limit: LONG,
        applies: all,
        integrated: true,
    },
    Case {
        name: "h_less",
        what: "less on a 500-line file, one page down, q: as h_vim, and no page of the file in the primary document (§5.7).",
        run: cases::h_less,
        needs: Needs::Tool("less"),
        limit: LONG,
        applies: all,
        integrated: true,
    },
    Case {
        name: "i_no_inference",
        what: "Printed text that looks like a prompt and commands makes no command or prompt block (§5.4 rule 6).",
        run: cases::i_no_inference,
        needs: Needs::Nothing,
        limit: LIMIT,
        applies: all,
        integrated: true,
    },
    Case {
        name: "j_multiline",
        what: "A command typed over three lines is one command block with the whole text (line feeds kept, ADR-021 §4) and its output.",
        run: cases::j_multiline,
        needs: Needs::Nothing,
        limit: LIMIT,
        applies: all,
        integrated: true,
    },
    Case {
        name: "j_unicode",
        what: "cd into ünï-本-🚀 and echo grüße-本-🚀: command text, output, and working directory intact (F-45: 本 holds byte 0x9C).",
        run: cases::j_unicode,
        needs: Needs::Nothing,
        limit: LIMIT,
        applies: all,
        integrated: true,
    },
    Case {
        name: "k_resize",
        what: "Resize to 80x24, 160x40, 100x30 while 3000 lines of 96 characters print: every logical line once, in order, none outside the command (§5.5 item 6, §6.3).",
        run: cases::k_resize,
        needs: Needs::Nothing,
        limit: LONG,
        applies: all,
        integrated: true,
    },
    Case {
        name: "p_policy",
        what: "PowerShell only: the session has no process-scope execution policy; records the scopes and the effective policy the PowerShell rows ran under (COMMON.md 2026-11-15).",
        run: cases::p_policy,
        needs: Needs::Nothing,
        limit: LIMIT,
        applies: powershell_only,
        integrated: true,
    },
    Case {
        name: "s_sequences",
        what: "Spike E part 1, in a session without integration (transport only): OSC 133, OSC 7, OSC 9;9, OSC 7711, DEC 2026, OSC 52, kitty keyboard query, each written between two program-made texts in one write and judged on the raw bytes. Fails if a marker family (the first four) is not exact on a non-degraded build; on the in-box build the outcome is recorded (ADR-015: degraded by design).",
        run: cases::s_sequences,
        needs: Needs::PrintfForCmd,
        limit: LIMIT,
        applies: all,
        integrated: false,
    },
    Case {
        name: "z_plain",
        what: "Integration off: the shell is usable, every block is GenericOutput and unverified, segmentation NotIntegrated, no command text or exit claimed (§5.4, rule 6).",
        run: cases::z_plain,
        needs: Needs::Nothing,
        limit: LIMIT,
        applies: all,
        integrated: false,
    },
];

fn shells() -> Vec<Shell> {
    Shell::ALL.into_iter().filter(|shell| shell.has_rows_on(std::env::consts::OS)).collect()
}

fn rows() -> Vec<RowSpec> {
    let mut rows = Vec::new();
    for build in Build::all() {
        for shell in shells() {
            for case in CASES.iter().filter(|case| (case.applies)(shell)) {
                rows.push(RowSpec {
                    build: build.name.to_owned(),
                    shell: shell.name().to_owned(),
                    case: case.name.to_owned(),
                    limit: case.limit,
                });
            }
        }
    }
    rows
}

fn header() -> Header {
    let machine = Machine::detect();
    let mut lines = vec![
        format!(
            "Platform: {} {}; run `{}`; at most {} sessions at a time.",
            std::env::consts::OS,
            std::env::consts::ARCH,
            report::run_id(),
            runner::SESSION_SLOTS
        ),
        "Every session: hermetic home, the profile's launch line, integration injected by the session runtime (`console_shell::plan_injection`); `PSExecutionPolicyPreference` removed from the environment, so PowerShell rows run under the machine's own execution policy (see the `p_policy` notes).".to_owned(),
    ];
    lines.extend(Build::all().iter().map(|build| format!("Build {}", build.describe())));
    lines.extend(machine.describe().into_iter().map(|line| format!("Shell {line}")));
    for tool in ["vim", "nvim", "less", "printf"] {
        lines.push(format!(
            "Tool {tool}: {}",
            machine.tool(tool).unwrap_or_else(|| "not installed".to_owned())
        ));
    }
    Header {
        lines,
        cases: CASES.iter().map(|case| (case.name.to_owned(), case.what.to_owned())).collect(),
        shells: shells().iter().map(|shell| shell.name().to_owned()).collect(),
        builds: Build::all().iter().map(|build| build.name.to_owned()).collect(),
        families: cases::FAMILIES
            .iter()
            .map(|(key, name, _, _)| ((*key).to_owned(), (*name).to_owned()))
            .collect(),
    }
}

fn result(spec: &RowSpec, verdict: Verdict, reason: String, started: Instant) -> RowResult {
    RowResult {
        build: spec.build.clone(),
        shell: spec.shell.clone(),
        case: spec.case.clone(),
        verdict,
        reason,
        detail: String::new(),
        facts: Vec::new(),
        millis: started.elapsed().as_millis(),
    }
}

/// Why a row cannot run here, if it cannot: only "not installed" or "refused".
fn skip_reason(
    spec: &RowSpec,
    case: &Case,
    shell: Shell,
    build: &Build,
    machine: &Machine,
) -> Option<String> {
    if let Err(reason) = &build.backend {
        return Some(reason.clone());
    }
    if let Err(reason) = machine.find(shell) {
        return Some(reason);
    }
    match case.needs {
        Needs::Nothing => {}
        Needs::Tool(name) => {
            let editor = name == "vim" && machine.tool("nvim").is_some();
            if !editor && machine.tool(name).is_none() {
                return Some(format!("not installed: {name}"));
            }
        }
        Needs::PrintfForCmd => {
            if shell == Shell::Cmd && machine.tool("printf").is_none() {
                return Some(
                    "not installed: printf (cmd cannot write an escape byte itself)".to_owned(),
                );
            }
        }
        Needs::Inner(inner) => {
            if let Err(reason) = machine.find(inner(shell)) {
                return Some(format!("inner shell {reason}"));
            }
        }
    }
    report::refusal(&report::run_dir(), &spec.build, &spec.shell)
        .map(|first| format!("refused by security software earlier in this run: {first}"))
}

/// A line of PowerShell's own refusal under the execution policy, if the stream has one.
fn policy_refusal(stream: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(stream);
    text.split(['\r', '\n'])
        .find(|line| {
            line.contains("running scripts is disabled") || line.contains("execution polic")
        })
        .map(|line| stream::printable_head(line.as_bytes(), stream, 400))
}

fn run_row(spec: &RowSpec, clock: &runner::Started) -> RowResult {
    let started = Instant::now();
    let Some(case) = CASES.iter().find(|case| case.name == spec.case) else {
        return result(spec, Verdict::Fail, "unknown case".to_owned(), started);
    };
    let (Some(shell), Some(build)) = (Shell::by_name(&spec.shell), Build::by_name(&spec.build))
    else {
        return result(spec, Verdict::Fail, "unknown shell or build".to_owned(), started);
    };
    let machine = Machine::detect();
    if let Some(reason) = skip_reason(spec, case, shell, &build, &machine) {
        return result(spec, Verdict::Skip, reason, started);
    }
    let (Ok(backend), Ok(found)) = (&build.backend, machine.find(shell)) else {
        return result(spec, Verdict::Fail, "checked above".to_owned(), started);
    };
    let _slot = match runner::session_slot() {
        Ok(slot) => slot,
        Err(error) => {
            return result(spec, Verdict::Fail, format!("no session slot: {error}"), started);
        }
    };
    clock.now();
    let started = Instant::now();
    let dir = report::run_dir();
    // Refusals are checked again inside the launch lock: another row may just have seen one.
    let options = Options { integrated: case.integrated, size: (120, 30), limit: spec.limit };
    let launched = report::serialized_launch(&dir, &spec.shell, || {
        if let Some(first) = report::refusal(&dir, &spec.build, &spec.shell) {
            return Err(StartError::Refused(format!("earlier in this run: {first}")));
        }
        let live = Live::start(backend, &found, &options);
        if let Err(StartError::Refused(text)) = &live {
            let _ = report::record_refusal(&dir, &spec.build, &spec.shell, text);
        }
        live
    });
    let live = match launched {
        Ok(Ok(live)) => live,
        Ok(Err(StartError::Refused(text))) => {
            return result(
                spec,
                Verdict::Skip,
                format!("refused by security software: {text}"),
                started,
            );
        }
        Ok(Err(StartError::Failed(text))) => return result(spec, Verdict::Fail, text, started),
        Err(error) => return result(spec, Verdict::Fail, format!("launch lock: {error}"), started),
    };
    // Create the files some cases use, in the session's own work directory.
    let work = live.work_dir();
    let lines: String = (1..=500).map(|n| format!("line {n}\n")).collect();
    let prepared = std::fs::write(work.join("lines.txt"), lines)
        .and_then(|()| std::fs::create_dir_all(work.join(cases::UNICODE_DIR)));
    let level = match live.level() {
        IntegrationLevel::Full => Level::Full,
        IntegrationLevel::Partial => Level::Prompt,
        IntegrationLevel::None => Level::Plain,
    };
    let mut ctx = Ctx {
        live,
        shell,
        dialect: Dialect::of(shell),
        level,
        machine,
        build: spec.build.clone(),
        failures: Vec::new(),
        facts: Vec::new(),
    };
    if let Err(error) = prepared {
        ctx.failures.push(format!("cannot prepare the work directory: {error}"));
    }
    let expected = if !case.integrated {
        Level::Plain
    } else if shell == Shell::Cmd {
        Level::Prompt
    } else {
        Level::Full
    };
    let level = ctx.level;
    ctx.check(level == expected, || format!("integration level {level:?}, expected {expected:?}"));
    let inherited = ctx.live.spawn_env_has(&["PSExecutionPolicyPreference"]);
    ctx.check(!inherited, || {
        "the session's environment has PSExecutionPolicyPreference".to_owned()
    });

    let mut skip = None;
    let outcome = if case.integrated {
        match ctx.wait_first_prompt() {
            Ok(_) => {
                if ctx.level == Level::Full {
                    let verification = ctx.live.session.info().verification;
                    ctx.check(verification == SessionVerification::Verified, || {
                        format!(
                            "verification {verification:?} at the first prompt, expected Verified"
                        )
                    });
                }
                (case.run)(&mut ctx)
            }
            Err(error) => {
                skip = policy_refusal(&ctx.live.stream());
                if ctx.level == Level::Prompt
                    && let Ok(doc) = ctx.live.doc(false)
                {
                    // Name the rule the document breaks, not only the wait that ran out.
                    let input_start =
                        ctx.live.stream().windows(13).any(|w| w == b"level=prompt\x1b");
                    let commands = doc.commands().len();
                    ctx.check(commands > 0, || {
                        format!(
                            "ADR-021 §2: the prompt-level input start (OSC 133 B with `level=prompt` \
                             seen in the stream: {input_start}) opened no command block; \
                             segmentation {:?}, {commands} command blocks",
                            doc.seg
                        )
                    });
                } else if ctx.level == Level::Full {
                    ctx.live.extend(Duration::from_secs(5));
                    let verification = ctx.live.session.info().verification;
                    let doc = ctx.live.doc(false).ok();
                    let seg = doc.as_ref().map(|doc| doc.seg);
                    let prompts = doc.as_ref().map(|doc| doc.prompts());
                    ctx.failures.push(format!(
                        "no prompt of the integration took effect: verification {verification:?}, \
                         segmentation {seg:?}, {prompts:?} prompt blocks"
                    ));
                }
                Err(error)
            }
        }
    } else {
        (case.run)(&mut ctx)
    };
    let mut detail = String::new();
    // The evidence is read after the row's limit; give the engine calls a moment.
    ctx.live.extend(Duration::from_secs(5));
    if outcome.is_err() || !ctx.failures.is_empty() {
        for failure in &ctx.failures {
            detail.push_str(&format!("check: {failure}\n"));
        }
        if let Err(error) = &outcome {
            detail.push_str(&format!("step: {error}\n"));
        }
        match ctx.live.doc(true) {
            Ok(doc) => detail.push_str(&format!("document:\n{}", doc.dump(40))),
            Err(error) => detail.push_str(&format!("document: not readable ({error})\n")),
        }
        detail.push_str(&format!(
            "stream tail: {}\n",
            stream::printable_tail(&ctx.live.stream(), 3000)
        ));
    }
    let Ctx { live, failures, mut facts, .. } = ctx;
    let (proof, clean) = live.finish();
    facts.push(("proof".to_owned(), proof.clone()));
    facts.push(("proof.clean".to_owned(), if clean { "yes" } else { "no" }.to_owned()));
    let (verdict, reason) = if let Some(refusal) = skip {
        (Verdict::Skip, format!("refused by the PowerShell execution policy: {refusal}"))
    } else if let Err(error) = outcome {
        match failures.first() {
            Some(first) => (Verdict::Fail, format!("{first}; then {error}")),
            None => (Verdict::Fail, error),
        }
    } else if let Some(first) = failures.first() {
        (
            Verdict::Fail,
            if failures.len() > 1 {
                format!("{first} (and {} more)", failures.len() - 1)
            } else {
                first.clone()
            },
        )
    } else if !clean {
        (Verdict::Fail, format!("the process proof failed: {proof}"))
    } else {
        (Verdict::Pass, String::new())
    };
    if !clean && verdict != Verdict::Pass {
        detail.push_str(&format!("process proof: {proof}\n"));
    }
    RowResult { detail, facts, ..result(spec, verdict, reason, started) }
}

fn main() {
    runner::main(&rows(), &header(), run_row);
}

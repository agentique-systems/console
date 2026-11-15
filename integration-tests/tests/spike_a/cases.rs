//! The cases of spec §14.3 Spike A (brief M1-21, "What to build" item 2), each asserted on
//! the block document. A case returns `Err` when a step did not happen within the row's time;
//! a check that does not hold is recorded in [`Ctx::check`] and the case goes on.

use console_blocks::SegPhase;
use console_blocks::engine::EventKind;
use console_domain::{BlockKind, BlockLifecycle, Trust};
use console_integration_tests::spike::judge;
use console_integration_tests::spike::shells::{Shell, msys_path};
use console_integration_tests::spike::stream::{self, Arrival, classify};
use console_mux::session::{LaunchPath, PlainReason, SessionVerification};

use crate::ctx::{Ctx, Dialect, Level, Step, rows_equal, within};

fn timeout(error: impl std::fmt::Display) -> String {
    error.to_string()
}

// ---------------------------------------------------------------------------------------
// a. boundaries
// ---------------------------------------------------------------------------------------

/// Three commands: prompt, command, and output blocks in order, with the command text, exit
/// code, and trust that spec §5.4 gives the shell's level.
pub fn a_boundaries(ctx: &mut Ctx) -> Step {
    let words = ["first-out", "second-out", "third-out"];
    let mut ids = Vec::new();
    let mut last = None;
    for word in words {
        let line = format!("echo {word}");
        let ran = ctx.run(&line)?;
        ctx.check_command(&ran, Some(&line), Some(0));
        let output = ctx.output(&ran.doc, ran.id, &[&line]);
        ctx.check(output == [word], || format!("{line}: output {output:?}, expected [{word:?}]"));
        ids.push(ran.id);
        last = Some(ran.doc);
    }
    let doc = last.ok_or("no command ran")?;
    let top: Vec<_> = doc.top_level().collect();
    let first = top.iter().position(|block| block.id == ids[0]);
    let third = top.iter().position(|block| block.id == ids[2]);
    match (first, third) {
        (Some(first), Some(third)) if first >= 1 && third + 1 < top.len() => {
            let kinds: Vec<BlockKind> =
                top[first - 1..=third + 1].iter().map(|block| block.kind).collect();
            use BlockKind::{Command as C, Prompt as P};
            ctx.check(kinds == [P, C, P, C, P, C, P], || {
                format!("top-level blocks around the three commands: {kinds:?}, expected P C P C P C P")
            });
        }
        _ => ctx.failures.push(format!(
            "the three commands are not each between two prompts at the top level: {first:?} {third:?}"
        )),
    }
    // The working directory, with the trust of the level (spec §5.4 table).
    let trust = ctx.trust();
    let cwd = doc.cwd.clone();
    ctx.check(
        cwd.as_ref().is_some_and(|cwd| cwd.value.ends_with("work") && cwd.trust == trust),
        || format!("working directory {cwd:?}, expected one that ends in `work`, {trust:?}"),
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------
// b. exit statuses
// ---------------------------------------------------------------------------------------

/// 0, 1, a large code, and a command that is not found; `exit unknown` where the shell
/// cannot report (spec §5.4 table, §4.6).
pub fn b_exit_status(ctx: &mut Ctx) -> Step {
    let commands: Vec<(String, i32)> = match ctx.dialect {
        Dialect::Posix => vec![
            ("true".into(), 0),
            ("false".into(), 1),
            ("(exit 255)".into(), 255),
            ("no-such-command-spa".into(), 127),
        ],
        Dialect::Fish => vec![
            ("true".into(), 0),
            ("false".into(), 1),
            ("fish -c 'exit 255'".into(), 255),
            ("no-such-command-spa".into(), 127),
        ],
        // A native program's code; a command that is not found fails the pipeline, and the
        // integration reports `$?` as 1 (spec §5.4 table: "derived from $?/$LASTEXITCODE").
        Dialect::PowerShell => vec![
            ("& $env:ComSpec /d /c exit 0".into(), 0),
            ("& $env:ComSpec /d /c exit 1".into(), 1),
            ("& $env:ComSpec /d /c exit 70000".into(), 70000),
            ("no-such-command-spa".into(), 1),
        ],
        Dialect::Cmd => vec![
            ("cmd /d /c exit 0".into(), 0),
            ("cmd /d /c exit 1".into(), 1),
            ("cmd /d /c exit 70000".into(), 70000),
            ("no-such-command-spa".into(), 0),
        ],
    };
    let mut seen = Vec::new();
    for (line, code) in commands {
        let ran = ctx.run(&line)?;
        ctx.check_command(&ran, Some(&line), Some(code));
        let exit = ran.doc.get(ran.id).and_then(|block| block.exit.clone());
        seen.push(format!("{line} -> {:?}", exit.map(|exit| (exit.value, exit.trust))));
    }
    ctx.note("exits", seen.join(", "));
    Ok(())
}

// ---------------------------------------------------------------------------------------
// c. output without a trailing newline, and empty output
// ---------------------------------------------------------------------------------------

/// Spec §5.5 item 3 and Scenario F: the block ends where the output ends, and the next
/// prompt is a block of its own; a command without output has an empty output region.
pub fn c_no_newline(ctx: &mut Ctx) -> Step {
    let (partial, empty) = match ctx.dialect {
        Dialect::Posix | Dialect::Fish => ("printf nonl-abc", "true"),
        Dialect::PowerShell => ("Write-Host -NoNewline nonl-abc", "$null"),
        Dialect::Cmd => ("<nul set /p =nonl-abc", "rem"),
    };
    let ran = ctx.run(partial)?;
    ctx.check_command(&ran, Some(partial), Some(0));
    let holders = rows_equal(&ran.doc, "nonl-abc");
    let inside = holders.iter().all(|block| within(&ran.doc, block.id, ran.id));
    ctx.check(holders.len() == 1 && inside, || {
        format!("`nonl-abc` is in {} rows (inside the command: {inside}); expected exactly one, in its output", holders.len())
    });
    let ends_open = ran.doc.descendants(ran.id).iter().any(|block| block.ends_without_newline)
        || ran.doc.get(ran.id).is_some_and(|block| block.ends_without_newline);
    // Whether the output really ended away from column 0 is read from the bytes: some shells
    // (PowerShell) write a line break themselves before their end marker. The program's text
    // is the last `nonl-abc` of the stream; what follows it up to the next OSC decides.
    let stream = ctx.live.stream();
    let text = b"nonl-abc";
    let last = stream.windows(text.len()).rposition(|window| window == text);
    let shell_newline = last.is_some_and(|at| {
        let rest = &stream[at + text.len()..];
        let end = rest.windows(2).position(|w| w == b"\x1b]").unwrap_or(rest.len());
        rest[..end].contains(&b'\n')
    });
    ctx.note(
        "ends_without_newline",
        format!(
            "{ends_open} (the shell wrote a line break before its end marker: {shell_newline})"
        ),
    );
    if ctx.level == Level::Full && last.is_some() {
        ctx.check(ends_open == !shell_newline, || {
            format!(
                "ends_without_newline is {ends_open}, but the bytes say the output ended {} \
                 column 0 (§5.5 item 3)",
                if shell_newline { "at" } else { "away from" }
            )
        });
    }
    let top: Vec<_> = ran.doc.top_level().collect();
    let next = top.iter().position(|block| block.id == ran.id).and_then(|at| top.get(at + 1));
    let next_ok = next.is_some_and(|block| {
        block.kind == BlockKind::Prompt
            && !block.rows.iter().any(|row| row.text.contains("nonl-abc"))
    });
    ctx.check(next_ok, || {
        "the block after the command is not a prompt of its own (Scenario F)".to_owned()
    });

    let ran = ctx.run(empty)?;
    ctx.check_command(&ran, Some(empty), Some(0));
    let output = ctx.output(&ran.doc, ran.id, &[empty]);
    ctx.check(output.is_empty(), || format!("{empty}: output {output:?}, expected none"));
    Ok(())
}

// ---------------------------------------------------------------------------------------
// d. cursor-up redraw inside one block
// ---------------------------------------------------------------------------------------

/// A progress display that rewrites its line 50 times with cursor-up: one block, the final
/// content once, nothing leaked into a neighbour (spec §5.5 items 1–2).
pub fn d_redraw(ctx: &mut Ctx) -> Step {
    let line = match ctx.dialect {
        Dialect::Posix => "printf 'start\\n\\n'; for i in $(seq 1 50); do printf '\\033[1A\\r\\033[Kstep %s of 50\\n' \"$i\"; done; printf 'done\\n'".to_owned(),
        Dialect::Fish => "printf 'start\\n\\n'; for i in (seq 1 50); printf '\\033[1A\\r\\033[Kstep %s of 50\\n' $i; end; printf 'done\\n'".to_owned(),
        Dialect::PowerShell => "$e=[char]27; [Console]::Write(\"start`n`n\"); foreach ($i in 1..50) { [Console]::Write(\"${e}[1A`r${e}[Kstep $i of 50`n\") }; [Console]::Write(\"done`n\")".to_owned(),
        Dialect::Cmd => {
            let printf = ctx.machine.tool("printf").ok_or("printf is not installed")?;
            format!(
                "echo start& echo.& (for /L %i in (1,1,50) do @\"{printf}\" \"\\033[1A\\r\\033[Kstep %i of 50\\n\")& echo done"
            )
        }
    };
    let ran = ctx.run(&line)?;
    ctx.check_command(&ran, Some(&line), Some(0));
    let steps: Vec<(String, bool)> = ran
        .doc
        .rows_where(|row| {
            let row = row.trim();
            row.starts_with("step ") && row.ends_with(" of 50") && !row.contains('%')
        })
        .into_iter()
        .map(|(block, row)| (row.trim().to_owned(), within(&ran.doc, block.id, ran.id)))
        .collect();
    ctx.check(steps == [("step 50 of 50".to_owned(), true)], || {
        format!("progress rows in the document (row, inside the command): {steps:?}; expected the last one once, inside")
    });
    let output = ctx.output(&ran.doc, ran.id, &[&line]);
    ctx.check(output == ["start", "step 50 of 50", "done"], || {
        format!("output {output:?}, expected start / step 50 of 50 / done")
    });
    Ok(())
}

// ---------------------------------------------------------------------------------------
// e. clear
// ---------------------------------------------------------------------------------------

/// `clear`, `Clear-Host`, `cls`: history stays, and the next prompt is scrolled to the top
/// (spec §5.5 item 4, ADR-021 §3, Scenario M).
pub fn e_clear(ctx: &mut Ctx) -> Step {
    let clears: &[&str] = match ctx.dialect {
        Dialect::Posix | Dialect::Fish => &["clear"],
        Dialect::PowerShell => &["Clear-Host", "cls"],
        Dialect::Cmd => &["cls"],
    };
    let first = ctx.run("echo before-clear")?;
    ctx.check_command(&first, Some("echo before-clear"), Some(0));
    for clear in clears {
        let before = ctx.live.doc(true).map_err(timeout)?;
        let events = ctx.live.events().len();
        let from = ctx.live.stream().len();
        let ran = ctx.run(clear)?;
        // The bytes the clear produced, for the evidence: how the terminal rendered it.
        let bytes = ctx.live.stream();
        let window = &bytes[from.min(bytes.len())..];
        let ed = [&b"\x1b[2J"[..], b"\x1b[3J", b"\x1b[J", b"\x1b[0J"]
            .iter()
            .filter(|seq| window.windows(seq.len()).any(|w| w == **seq))
            .map(|seq| stream::printable(seq))
            .collect::<Vec<_>>();
        ctx.note(
            &format!("clear_bytes.{clear}"),
            format!(
                "{} bytes, erase-display sequences {ed:?}, starts {}",
                window.len(),
                stream::printable_head(&window[..window.len().min(400)], &bytes, 200)
            ),
        );
        ctx.check_command(&ran, Some(clear), Some(0));
        let kept: Vec<_> = before.blocks.iter().map(|block| block.id).collect();
        let now: Vec<_> =
            ran.doc.blocks.iter().map(|block| block.id).filter(|id| kept.contains(id)).collect();
        ctx.check(now == kept, || {
            format!("{clear}: blocks were removed or reordered ({} of {})", now.len(), kept.len())
        });
        let still = rows_equal(&ran.doc, "before-clear").len();
        ctx.check(still == 1, || {
            format!("{clear}: `before-clear` is in {still} rows after the clear, expected 1")
        });
        let scrolled: Vec<_> = ctx.live.events()[events..]
            .iter()
            .filter_map(|event| match event {
                EventKind::ScrollBlockToTop { id } => Some(*id),
                _ => None,
            })
            .collect();
        let at = ran.doc.position(ran.id);
        let after_clear = scrolled
            .iter()
            .any(|id| ran.doc.position(*id).zip(at).is_some_and(|(pos, clear)| pos > clear));
        ctx.note(&format!("scroll_to_top.{clear}"), format!("{} event(s)", scrolled.len()));
        ctx.check(after_clear, || {
            format!("{clear}: no ScrollBlockToTop for a block after the clear (events {scrolled:?}); §5.5 item 4 / ADR-021 §3")
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// f. background output after the next prompt
// ---------------------------------------------------------------------------------------

/// Output of a background job that arrives at the next prompt: kept once, not in the
/// finished block of the command that started it (spec §5.3 "finished blocks are immutable",
/// §5.5 item 5).
pub fn f_background(ctx: &mut Ctx) -> Step {
    let line = match ctx.dialect {
        Dialect::Posix => "(sleep 1; echo bg-\"late\") &",
        Dialect::Fish => "fish -c 'sleep 1; echo bg-\"late\"' &",
        Dialect::PowerShell => {
            "Start-Process -NoNewWindow -FilePath $env:ComSpec -ArgumentList '/d /c ping -n 2 127.0.0.1 >nul & echo bg-lat^e'"
        }
        Dialect::Cmd => "start /b cmd /d /c \"ping -n 2 127.0.0.1 >nul & echo bg-lat^e\"",
    };
    let ran = ctx.run(line)?;
    ctx.check_command(&ran, Some(line), Some(0));
    // The attribution is judged when the bytes have arrived. Spec §5.5 item 5: bytes that
    // arrive while the user edits go into the prompt block's screen "as in a normal terminal",
    // and the shell's line editor may then redraw over them, as it would in any terminal.
    let arrived = ctx
        .live
        .wait_doc("the background output", true, |doc| {
            (!doc.rows_where(|row| row.contains("bg-late")).is_empty()).then(|| doc.clone())
        })
        .map_err(timeout)?;
    let starter_rows: Vec<Vec<String>> = arrived
        .descendants(ran.id)
        .iter()
        .map(|block| block.texts().into_iter().map(str::to_owned).collect())
        .collect();
    let after = ctx.run("echo after-bg")?;
    ctx.check_command(&after, Some("echo after-bg"), Some(0));
    let survived = after.doc.rows_where(|row| row.contains("bg-late")).len();
    ctx.note("background_kept_after_the_next_command", format!("{survived} row(s)"));
    let starter_now: Vec<Vec<String>> = after
        .doc
        .descendants(ran.id)
        .iter()
        .map(|block| block.texts().into_iter().map(str::to_owned).collect())
        .collect();
    ctx.check(starter_now == starter_rows, || {
        "the finished block of the command that started the job changed (§5.3)".to_owned()
    });
    let doc = &arrived;
    let holders: Vec<_> = doc
        .rows_where(|row| row.contains("bg-late"))
        .into_iter()
        .map(|(block, _)| block.clone())
        .collect();
    ctx.check(holders.len() == 1, || {
        format!(
            "`bg-late` is in {} rows when it arrived, expected exactly 1 (nothing lost or doubled)",
            holders.len()
        )
    });
    if let Some(holder) = holders.first() {
        let start = doc.position(ran.id).unwrap_or(usize::MAX);
        let position = doc.position(holder.id).unwrap_or(0);
        let in_starter = within(doc, holder.id, ran.id);
        let later_command = doc.commands().into_iter().any(|command| {
            doc.position(command.id) > Some(start) && within(doc, holder.id, command.id)
        });
        let allowed = matches!(holder.kind, BlockKind::Prompt | BlockKind::GenericOutput)
            || (ctx.level == Level::Prompt && later_command);
        ctx.note(
            "background_block",
            format!("{:?} (parent {:?})", holder.kind, holder.parent.is_some()),
        );
        ctx.check(!in_starter && position > start && allowed, || {
            format!(
                "`bg-late` is in a {:?} block (inside the finished starter: {in_starter}, after it: {}); expected a prompt or between-commands block after it (§5.5 item 5)",
                holder.kind,
                position > start
            )
        });
    }
    // At prompt level `echo after-bg` was typed into the region that cmd's input start had
    // opened, where the background output arrived (ADR-021 §2): what the region held when the
    // line was typed comes before its echo, and stays there.
    let waited = judge::rows_below(&arrived, after.id);
    let judged = judge::output_after_waiting(
        &after.doc,
        after.id,
        "echo after-bg",
        &waited,
        ctx.level,
        "after-bg",
    );
    if let Err(failure) = judged {
        ctx.failures.push(failure);
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// g. nested shells
// ---------------------------------------------------------------------------------------

/// The inner shell of `g_nested` for each outer shell.
pub fn nested_inner(outer: Shell) -> Shell {
    match outer {
        Shell::Pwsh | Shell::WindowsPowerShell | Shell::Zsh | Shell::Fish => Shell::Bash,
        Shell::Bash => Shell::Pwsh,
        Shell::Cmd => Shell::WindowsPowerShell,
    }
}

/// A cmd `PROMPT` with open-channel markers and no `aid`, ending in a space so that no
/// argument ends in a backslash.
const INNER_CMD_PROMPT: &str = "$E]133;D$E\\$E]133;A$E\\inner$G$E]133;B$E\\$S";
/// A bash `PS1` with open-channel markers and no `aid`.
const INNER_PS1: &str = "\\[\\e]133;D\\a\\e]133;A\\a\\]inner\\$ \\[\\e]133;B\\a\\]";
/// A PowerShell prompt function with open-channel markers and no `aid`, typed into the inner
/// shell (never passed on a command line).
const INNER_PROMPT_FN: &str = "function prompt { \"$([char]27)]133;D$([char]7)$([char]27)]133;A$([char]7)inner> $([char]27)]133;B$([char]7)\" }";

/// A shell inside the session's shell, made to print open-channel prompt markers: the outer
/// command stays one block, and the inner markers forge no outer boundary (spec §5.4 rules
/// 2–3, ADR-021 §1).
pub fn g_nested(ctx: &mut Ctx, inner: Shell) -> Step {
    let program = ctx.machine.find(inner)?.launch.program;
    let launch = match (ctx.dialect, inner) {
        (Dialect::PowerShell, Shell::Bash) => {
            format!("$env:PS1='{INNER_PS1}'; & '{program}' --norc --noprofile -i")
        }
        (Dialect::PowerShell, Shell::Cmd) => {
            format!("& '{program}' --% /d /k prompt {INNER_CMD_PROMPT}")
        }
        (Dialect::Posix, Shell::Cmd) => {
            format!(
                "MSYS_NO_PATHCONV=1 '{}' /d /k 'prompt {INNER_CMD_PROMPT}'",
                msys_path(&program)
            )
        }
        (Dialect::Posix | Dialect::Fish, Shell::Bash) => {
            format!("env PS1='{INNER_PS1}' '{}' --norc --noprofile -i", msys_path(&program))
        }
        (Dialect::Posix | Dialect::Fish, _) => format!("'{}' -NoLogo", msys_path(&program)),
        (Dialect::Cmd, Shell::Cmd) => format!("\"{program}\" /d /k prompt {INNER_CMD_PROMPT}"),
        (Dialect::Cmd, Shell::Bash) => {
            format!("set \"PS1={INNER_PS1}\" & \"{program}\" --norc --noprofile -i")
        }
        (Dialect::Cmd, _) => format!("\"{program}\" -NoLogo"),
        (Dialect::PowerShell, _) => format!("& '{program}' -NoLogo"),
    };
    let before = ctx.live.doc(false).map_err(timeout)?;
    let prompts = before.prompts();
    let commands = before.commands().len();
    let open = before.commands().last().filter(|block| !block.is_closed()).map(|block| block.id);
    ctx.live.type_line(&launch).map_err(timeout)?;
    let is_inner_prompt = |row: &str| {
        let row = row.trim();
        row.ends_with("inner$") || row.ends_with("inner>")
    };
    if matches!(inner, Shell::Pwsh | Shell::WindowsPowerShell) {
        ctx.live
            .wait_doc("the inner PowerShell's prompt", true, |doc| {
                (!doc
                    .rows_where(|row| row.trim().starts_with("PS ") && row.trim().ends_with('>'))
                    .is_empty())
                .then_some(())
            })
            .map_err(timeout)?;
        ctx.live.type_line(INNER_PROMPT_FN).map_err(timeout)?;
    }
    ctx.live
        .wait_doc("the inner shell's marked prompt", true, |doc| {
            (!doc.rows_where(is_inner_prompt).is_empty()).then_some(())
        })
        .map_err(timeout)?;
    ctx.live.type_line("echo inner-hi").map_err(timeout)?;
    ctx.live
        .wait_doc("the inner shell's output", true, |doc| {
            (!rows_equal(doc, "inner-hi").is_empty()).then_some(())
        })
        .map_err(timeout)?;
    ctx.live.type_line("exit").map_err(timeout)?;
    let level = ctx.level;
    let id = ctx
        .live
        .wait_doc("the outer prompt after the inner shell", false, |doc| {
            if !ctx.is_ready(doc, prompts) {
                return None;
            }
            let id = match level {
                Level::Prompt => open?,
                _ => doc.commands().get(commands)?.id,
            };
            doc.get(id).filter(|block| block.is_closed()).map(|block| block.id)
        })
        .map_err(timeout)?;
    let doc = ctx.live.doc(true).map_err(timeout)?;
    let ran = crate::ctx::Ran { id, doc };
    ctx.check_command(&ran, Some(&launch), Some(0));
    let doc = &ran.doc;
    // Only the next outer prompt follows; at prompt level with the command block its input
    // start opened, waiting with the cursor in its region (ADR-021 §2).
    if let Err(failure) = judge::after_outer_command(doc, id, ctx.level) {
        ctx.failures.push(failure);
    }
    let holders = rows_equal(doc, "inner-hi");
    let inside = holders.iter().all(|block| within(doc, block.id, id));
    ctx.check(holders.len() == 1 && inside, || {
        format!(
            "`inner-hi` is in {} rows (inside the outer command: {inside}); expected 1, inside",
            holders.len()
        )
    });
    let below = doc.descendants(id);
    let verified_inner: Vec<_> = below
        .iter()
        .filter(|block| {
            matches!(block.kind, BlockKind::Prompt | BlockKind::Command)
                && block.trust == Trust::Verified
        })
        .map(|block| block.kind)
        .collect();
    ctx.check(verified_inner.is_empty(), || {
        format!("inner blocks labelled Verified: {verified_inner:?} (rule 2)")
    });
    let kinds: Vec<String> =
        below.iter().map(|block| format!("{:?}/{:?}", block.kind, block.trust)).collect();
    ctx.note("inner_blocks", kinds.join(" "));
    Ok(())
}

// ---------------------------------------------------------------------------------------
// h. alt-screen programs
// ---------------------------------------------------------------------------------------

fn tool_line(ctx: &Ctx, name: &str, args: &str) -> Result<String, String> {
    let path = ctx.machine.tool(name).ok_or_else(|| format!("not installed: {name}"))?;
    Ok(match ctx.dialect {
        Dialect::Posix | Dialect::Fish => {
            if cfg!(windows) {
                format!("'{}' {args}", msys_path(&path))
            } else {
                format!("{name} {args}")
            }
        }
        Dialect::PowerShell => format!("& '{path}' {args}"),
        Dialect::Cmd => format!("\"{path}\" {args}"),
    })
}

/// A test on the rows of the alt screen.
type Screen<'a> = &'a dyn Fn(&[String]) -> bool;

/// Runs a full-screen program, drives it with `keys` once `drawn` holds for its screen, and
/// checks the alt-screen context and the primary document (spec §5.7).
fn alt_program(
    ctx: &mut Ctx,
    line: &str,
    drawn: Screen<'_>,
    steps: &[(&str, Screen<'_>)],
    last_keys: &str,
) -> Step {
    let before = ctx.live.doc(true).map_err(timeout)?;
    let prompts = before.prompts();
    let commands = before.commands().len();
    let open = before.commands().last().filter(|block| !block.is_closed()).map(|block| block.id);
    ctx.live.type_line(line).map_err(timeout)?;
    let running = ctx
        .live
        .wait_doc("the program's alt screen", true, |doc| {
            let rows = doc.alt_rows.as_deref()?;
            (doc.alt.is_some() && drawn(rows)).then(|| doc.clone())
        })
        .map_err(timeout)?;
    let target = match ctx.level {
        Level::Prompt => open,
        _ => running.commands().get(commands).map(|block| block.id),
    };
    let alt = running.alt;
    ctx.check(
        running.seg.alt_screen && target.is_some() && alt.and_then(|alt| alt.command) == target,
        || {
            format!(
                "while running: alt context {alt:?}, segmentation {:?}, command {target:?}",
                running.seg
            )
        },
    );
    for (keys, shown) in steps {
        ctx.live.send(keys.as_bytes()).map_err(timeout)?;
        ctx.live
            .wait_doc("the program's next screen", true, |doc| {
                doc.alt_rows.as_deref().filter(|rows| shown(rows)).map(drop)
            })
            .map_err(timeout)?;
    }
    ctx.live.send(last_keys.as_bytes()).map_err(timeout)?;
    let level = ctx.level;
    let id = ctx
        .live
        .wait_doc("the prompt after the program", false, |doc| {
            if !ctx.is_ready(doc, prompts) {
                return None;
            }
            let id = match level {
                Level::Prompt => open?,
                _ => doc.commands().get(commands)?.id,
            };
            doc.get(id).filter(|block| block.is_closed()).map(|block| block.id)
        })
        .map_err(timeout)?;
    let doc = ctx.live.doc(true).map_err(timeout)?;
    let ran = crate::ctx::Ran { id, doc };
    ctx.check_command(&ran, Some(line), Some(0));
    let doc = &ran.doc;
    ctx.check(doc.alt.is_none() && !doc.seg.alt_screen, || {
        format!("after the program: alt {:?}, {:?}", doc.alt, doc.seg)
    });
    // The primary document is not changed by the program: every block that was closed before
    // it started still has its rows (spec §5.3: finished blocks are immutable).
    for block in before.blocks.iter().filter(|block| block.is_closed()) {
        let same = doc.get(block.id).is_some_and(|now| now.rows == block.rows);
        ctx.check(same, || {
            format!("block {:?} ({:?}) changed while the program ran", block.id, block.kind)
        });
    }
    Ok(())
}

/// `vim` (or `nvim`) opened and quit with typed keys.
pub fn h_vim(ctx: &mut Ctx) -> Step {
    let line = if ctx.machine.tool("nvim").is_some() {
        tool_line(ctx, "nvim", "--clean -n")?
    } else {
        tool_line(ctx, "vim", "-u NONE -i NONE -N -n")?
    };
    let drawn = |rows: &[String]| rows.iter().filter(|row| row.trim() == "~").count() >= 3;
    alt_program(ctx, &line, &drawn, &[], ":q!\r")?;
    let doc = ctx.live.doc(true).map_err(timeout)?;
    let tildes = rows_equal(&doc, "~").len();
    ctx.check(tildes == 0, || {
        format!("{tildes} rows of the editor's screen are in the primary document")
    });
    Ok(())
}

/// `less` on a 500-line file, one page down, and `q`.
pub fn h_less(ctx: &mut Ctx) -> Step {
    let line = tool_line(ctx, "less", "lines.txt")?;
    let first = |rows: &[String]| rows.iter().any(|row| row.trim() == "line 1");
    let paged = |rows: &[String]| {
        !rows.iter().any(|row| row.trim() == "line 1")
            && rows.iter().any(|row| {
                row.trim()
                    .strip_prefix("line ")
                    .and_then(|n| n.parse::<u32>().ok())
                    .is_some_and(|n| n >= 20)
            })
    };
    alt_program(ctx, &line, &first, &[(" ", &paged)], "q")?;
    let doc = ctx.live.doc(true).map_err(timeout)?;
    let leaked = doc
        .rows_where(|row| {
            row.trim().strip_prefix("line ").is_some_and(|n| n.parse::<u32>().is_ok())
        })
        .len();
    ctx.check(leaked == 0, || {
        format!("{leaked} rows of the pager's screen are in the primary document")
    });
    Ok(())
}

// ---------------------------------------------------------------------------------------
// i. no reconstruction from visible text
// ---------------------------------------------------------------------------------------

/// A program prints text that looks like a prompt and commands: no command block comes of it
/// (spec §5.4 rule 6, §14.3 "No reconstruction of commands from visible text").
pub fn i_no_inference(ctx: &mut Ctx) -> Step {
    let line = match ctx.dialect {
        Dialect::Posix | Dialect::Fish => {
            "printf 'PS C:\\\\fake> echo forged\\nforged-out\\nuser@host:~$ ls -la\\n'"
        }
        Dialect::PowerShell => {
            "[Console]::Write(\"PS C:\\fake> echo forged`nforged-out`nuser@host:~`$ ls -la`n\")"
        }
        Dialect::Cmd => "echo PS C:\\fake^> echo forged& echo forged-out& echo user@host:~$ ls -la",
    };
    let before = ctx.live.doc(false).map_err(timeout)?;
    let ran = ctx.run(line)?;
    ctx.check_command(&ran, Some(line), Some(0));
    let doc = &ran.doc;
    let added_commands = doc.commands().len() - before.commands().len();
    let added_prompts = doc.prompts() - before.prompts();
    ctx.check(added_commands == 1 && added_prompts == 1, || {
        format!("{added_commands} command and {added_prompts} prompt blocks were added; expected 1 and 1")
    });
    let forged: Vec<_> = doc
        .blocks
        .iter()
        .filter(|block| block.kind == BlockKind::Command && block.id != ran.id)
        .filter_map(|block| block.text.as_ref())
        .filter(|text| text.value.contains("forged") || text.value.contains("ls -la"))
        .map(|text| text.value.clone())
        .collect();
    ctx.check(forged.is_empty(), || format!("command blocks made from printed text: {forged:?}"));
    let output = ctx.output(doc, ran.id, &[line]);
    ctx.check(output.iter().any(|row| row == "forged-out"), || {
        format!("the printed text is not the command's output: {output:?}")
    });
    Ok(())
}

// ---------------------------------------------------------------------------------------
// j. multi-line and non-ASCII commands
// ---------------------------------------------------------------------------------------

/// A command typed over three lines is one command block, with its text as the shell reports
/// it (ADR-021 §4: line feeds kept).
pub fn j_multiline(ctx: &mut Ctx) -> Step {
    let lines: &[&str] = match ctx.dialect {
        Dialect::Posix => &["for x in m1 m2; do", "echo \"<$x>\"", "done"],
        Dialect::Fish => &["for x in m1 m2", "echo \"<$x>\"", "end"],
        Dialect::PowerShell => &["foreach ($x in 'm1','m2') {", "\"<$x>\"", "}"],
        Dialect::Cmd => &["(", "echo ^<m1^>", "echo ^<m2^>", ")"],
    };
    let before = ctx.live.doc(false).map_err(timeout)?;
    let input: String = lines.iter().map(|line| format!("{line}\r")).collect();
    let ran = ctx.run_input(&input)?;
    let exact = (ctx.dialect == Dialect::PowerShell).then(|| lines.join("\n"));
    ctx.check_command(&ran, exact.as_deref(), Some(0));
    let doc = &ran.doc;
    ctx.check(
        doc.commands().len() == before.commands().len() + 1
            && doc.prompts() == before.prompts() + 1,
        || "the multi-line command is not exactly one command block between two prompts".to_owned(),
    );
    if let Some(text) = doc.get(ran.id).and_then(|block| block.text.clone()) {
        ctx.note("text", text.value.replace('\n', "\\n"));
        if ctx.level == Level::Full {
            let whole =
                text.value.contains(lines[0]) && text.value.contains(lines[lines.len() - 1]);
            ctx.check(whole && !doc.get(ran.id).is_some_and(|block| block.text_lossy), || {
                format!("command text {:?} is not the whole multi-line command", text.value)
            });
        }
    } else if ctx.level == Level::Full {
        ctx.failures.push("the multi-line command has no command text".to_owned());
    }
    let output = ctx.output(doc, ran.id, lines);
    let wanted: Vec<String> = output.iter().filter(|row| row.starts_with("<m")).cloned().collect();
    ctx.check(wanted == ["<m1>", "<m2>"], || format!("output {output:?}, expected <m1> and <m2>"));
    Ok(())
}

/// The name of the directory with non-ASCII text that the harness creates in the work
/// directory. `本` is E6 9C AC in UTF-8: its middle byte is the 8-bit string terminator
/// (STATUS F-45).
pub const UNICODE_DIR: &str = "ünï-本-🚀";

/// A UTF-8 path and a command with emoji: text, output, and working directory intact.
pub fn j_unicode(ctx: &mut Ctx) -> Step {
    let cd = match ctx.dialect {
        Dialect::Cmd => format!("cd {UNICODE_DIR}"),
        _ => format!("cd '{UNICODE_DIR}'"),
    };
    let ran = ctx.run(&cd)?;
    ctx.check_command(&ran, Some(&cd), Some(0));
    let echo = "echo grüße-本-🚀";
    let ran = ctx.run(echo)?;
    ctx.check_command(&ran, Some(echo), Some(0));
    let output = ctx.output(&ran.doc, ran.id, &[echo]);
    ctx.check(output == ["grüße-本-🚀"], || {
        format!("output {output:?}, expected [\"grüße-本-🚀\"]")
    });
    let trust = ctx.trust();
    let cwd = ran.doc.cwd.clone();
    ctx.check(
        cwd.as_ref().is_some_and(|cwd| cwd.value.ends_with(UNICODE_DIR) && cwd.trust == trust),
        || {
            format!(
                "working directory {cwd:?}, expected one that ends in {UNICODE_DIR:?}, {trust:?}"
            )
        },
    );
    if ctx.level == Level::Full {
        let record = ran.doc.get(ran.id).and_then(|block| block.cwd.clone());
        ctx.check(record.as_ref().is_some_and(|cwd| cwd.value.ends_with(UNICODE_DIR)), || {
            format!("the command's recorded directory is {record:?}")
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// k. resize while printing
// ---------------------------------------------------------------------------------------

const FIRST_LINE: u32 = 1001;
const LAST_LINE: u32 = 4000;

fn pad() -> String {
    (0..90).map(|index| char::from(b'a' + (index % 26) as u8)).collect()
}

/// Resize to three sizes while a command prints 3000 lines that wrap at the smallest width:
/// no logical line lost or duplicated (spec §5.5 item 6, §6.3).
pub fn k_resize(ctx: &mut Ctx) -> Step {
    let pad = pad();
    let line = match ctx.dialect {
        Dialect::Posix => format!(
            "for ((i={FIRST_LINE};i<={LAST_LINE};i++)); do printf 'k%d-%s\\n' $i {pad}; if ((i%100==0)); then sleep 0.05; fi; done"
        ),
        Dialect::Fish => format!(
            "for i in (seq {FIRST_LINE} {LAST_LINE}); printf 'k%d-%s\\n' $i {pad}; if test (math $i % 100) -eq 0; sleep 0.05; end; end"
        ),
        Dialect::PowerShell => format!(
            "foreach ($i in {FIRST_LINE}..{LAST_LINE}) {{ [Console]::WriteLine(\"k$i-{pad}\"); if ($i % 100 -eq 0) {{ Start-Sleep -Milliseconds 50 }} }}"
        ),
        Dialect::Cmd => format!("for /L %i in ({FIRST_LINE},1,{LAST_LINE}) do @echo k%i-{pad}"),
    };
    let total = u64::from(LAST_LINE - FIRST_LINE + 1) * (pad.len() as u64 + 7);
    let before = ctx.live.doc(false).map_err(timeout)?;
    let prompts = before.prompts();
    let commands = before.commands().len();
    let open = before.commands().last().filter(|block| !block.is_closed()).map(|block| block.id);
    let start = ctx.live.session.stats().bytes_read;
    ctx.live.type_line(&line).map_err(timeout)?;
    let mut landed = Vec::new();
    for (share, (cols, rows)) in [(15u64, (80u16, 24u16)), (40, (160, 40)), (65, (100, 30))] {
        let threshold = start + total * share / 100;
        let stats = ctx
            .live
            .wait_stats(&format!("{share}% of the output"), |stats| stats.bytes_read >= threshold)
            .map_err(timeout)?;
        let open_now = ctx.live.doc(false).map_err(timeout)?;
        let still = open_now.seg.phase == SegPhase::Executing && open_now.prompts() == prompts;
        if let Err(error) = ctx.live.resize(cols, rows) {
            ctx.failures.push(format!("resize to {cols}x{rows} refused: {error}"));
        }
        landed.push(format!(
            "{cols}x{rows} at {} bytes (command running: {still})",
            stats.bytes_read - start
        ));
        let seg = open_now.seg;
        let now_prompts = open_now.prompts();
        ctx.check(still, || {
            format!(
                "at the resize to {cols}x{rows} ({} bytes read) the document did not show the \
                 command running: segmentation {seg:?}, {now_prompts} prompts (before: {prompts})",
                stats.bytes_read - start
            )
        });
    }
    ctx.note("resizes", landed.join(", "));
    let level = ctx.level;
    let id = ctx
        .live
        .wait_doc("the prompt after the output", false, |doc| {
            if !ctx.is_ready(doc, prompts) {
                return None;
            }
            let id = match level {
                Level::Prompt => open?,
                _ => doc.commands().get(commands)?.id,
            };
            doc.get(id).filter(|block| block.is_closed()).map(|block| block.id)
        })
        .map_err(timeout)?;
    let doc = ctx.live.doc(true).map_err(timeout)?;
    let ran = crate::ctx::Ran { id, doc };
    ctx.check_command(&ran, Some(&line), Some(0));
    let doc = &ran.doc;
    ctx.check(doc.size == (100, 30), || format!("final size {:?}, expected 100x30", doc.size));
    let suffix = format!("-{pad}");
    let numbered = |text: &str| -> Option<u32> {
        let text = text.trim();
        text.strip_prefix('k')?.strip_suffix(suffix.as_str())?.parse().ok()
    };
    let mut inside = Vec::new();
    let mut mangled = 0usize;
    let mut elsewhere = 0usize;
    for block in &doc.blocks {
        let below = within(doc, block.id, id);
        for logical in block.logical_lines() {
            match numbered(&logical) {
                Some(n) if below => inside.push(n),
                Some(_) => elsewhere += 1,
                None if below
                    && logical.trim().starts_with('k')
                    && logical.contains("abcdefgh") =>
                {
                    mangled += 1
                }
                None => {}
            }
        }
    }
    let expected: Vec<u32> = (FIRST_LINE..=LAST_LINE).collect();
    let missing = expected.iter().filter(|n| !inside.contains(n)).count();
    let mut sorted = inside.clone();
    sorted.sort_unstable();
    sorted.dedup();
    let duplicated = inside.len() - sorted.len();
    ctx.note("lines", format!("{} found, {missing} missing, {duplicated} duplicated, {mangled} mangled, {elsewhere} outside", inside.len()));
    ctx.check(inside == expected && mangled == 0 && elsewhere == 0, || {
        let first_bad = inside.iter().zip(&expected).position(|(got, want)| got != want);
        format!(
            "logical lines: {} found, {missing} missing, {duplicated} duplicated, {mangled} mangled, {elsewhere} outside the command; first difference at index {first_bad:?}",
            inside.len()
        )
    });
    Ok(())
}

// ---------------------------------------------------------------------------------------
// p. execution policy (PowerShell only)
// ---------------------------------------------------------------------------------------

/// Which execution policy the PowerShell rows run under: the session environment carries no
/// process-scope override, so it is the machine's own (COMMON.md, lead 2026-11-15).
pub fn p_policy(ctx: &mut Ctx) -> Step {
    let scopes = "(Get-ExecutionPolicy -List | ForEach-Object { \"$($_.Scope)=$($_.ExecutionPolicy)\" }) -join ','";
    let ran = ctx.run(scopes)?;
    ctx.check_command(&ran, Some(scopes), Some(0));
    let output = ctx.output(&ran.doc, ran.id, &[scopes]);
    ctx.note("policy_scopes", output.join(" "));
    ctx.check(output.iter().any(|row| row.contains("Process=Undefined")), || {
        format!("the process scope is set in the session: {output:?}")
    });
    let effective = "Get-ExecutionPolicy";
    let ran = ctx.run(effective)?;
    let output = ctx.output(&ran.doc, ran.id, &[effective]);
    ctx.note("policy_effective", output.join(" "));
    let probe = "\"[policy-env:$env:PSExecutionPolicyPreference]\"";
    let ran = ctx.run(probe)?;
    let output = ctx.output(&ran.doc, ran.id, &[probe]);
    ctx.check(output == ["[policy-env:]"], || {
        format!(
            "the probe of PSExecutionPolicyPreference printed {output:?} in its output block, \
             expected [\"[policy-env:]\"] (the session's environment itself is checked by name \
             in every row)"
        )
    });
    Ok(())
}

// ---------------------------------------------------------------------------------------
// s. sequence families (Spike E part 1)
// ---------------------------------------------------------------------------------------

/// The families of spec §14.3 Spike E part 1 that the brief names: fact key, display name,
/// the sequence (with BEL as the string terminator), and whether segmentation depends on its
/// exact position (spec §5.3 "ConPTY caveat" MUST 2).
pub const FAMILIES: &[(&str, &str, &str, bool)] = &[
    ("seq.osc133", "OSC 133", "\x1b]133;D;0;aid=spike\x07", true),
    ("seq.osc7", "OSC 7", "\x1b]7;file://spike/probe\x07", true),
    ("seq.osc9_9", "OSC 9;9", "\x1b]9;9;C:\\probe\x07", true),
    ("seq.osc7711", "OSC 7711", "\x1b]7711;0;probe\x07", true),
    ("seq.dec2026", "DEC 2026", "\x1b[?2026h\x1b[?2026l", false),
    ("seq.osc52", "OSC 52", "\x1b]52;c;c3Bpa2U=\x07", false),
    ("seq.kitty_kbd", "kitty keyboard query", "\x1b[?u", false),
];

fn marker(index: usize) -> (String, String) {
    let letter = char::from(b'a' + index as u8);
    (format!("[[{letter}:"), format!(":{letter}]]"))
}

/// One write with every family between its two pieces of text; judged on the raw bytes.
///
/// The transport is measured in a session **without** integration, so that the measurement
/// does not depend on segmentation working for the shell (a cmd or in-box row whose
/// integration fails is still measured). The texts around each sequence are produced by the
/// program (`[[` + `a` + `:`), so the echo of the typed line never contains them.
pub fn s_sequences(ctx: &mut Ctx) -> Step {
    ctx.fact("seq", "1");
    for (key, ..) in FAMILIES {
        ctx.fact(key, "not measured (the probe did not run to its end)");
    }
    let mut posix = String::new();
    let mut args = String::new();
    let mut powershell = String::new();
    for (index, (_, _, sequence, _)) in FAMILIES.iter().enumerate() {
        let letter = char::from(b'a' + index as u8);
        let octal =
            sequence.replace('\x1b', "\\033").replace('\x07', "\\007").replace("C:\\", "C:\\\\");
        posix.push_str(&format!("[[%s:{octal}:%s]]"));
        args.push_str(&format!(" {letter} {letter}"));
        let ps = sequence.replace('\x1b', "${e}").replace('\x07', "${b}");
        powershell.push_str(&format!("[[$('{letter}'):{ps}:$('{letter}')]]"));
    }
    let line = match ctx.dialect {
        Dialect::Posix | Dialect::Fish => format!("printf '{posix}\\n'{args}"),
        Dialect::PowerShell => {
            format!("$e=[char]27; $b=[char]7; [Console]::Write(\"{powershell}`n\")")
        }
        Dialect::Cmd => {
            let printf = ctx.machine.tool("printf").ok_or("printf is not installed")?;
            format!("\"{printf}\" \"{posix}\\n\"{args}")
        }
    };
    ctx.live
        .wait_doc("the shell's first output", true, |doc| {
            (!doc.rows_where(|row| !row.trim().is_empty()).is_empty()).then_some(())
        })
        .map_err(timeout)?;
    let from = ctx.live.stream().len();
    ctx.live.type_line(&line).map_err(timeout)?;
    let (_, last_after) = marker(FAMILIES.len() - 1);
    // One write: when the text after the last sequence has arrived, everything before it has.
    ctx.live
        .wait_doc("the probe's output", false, |_| {
            let stream = ctx.live.stream();
            let window = &stream[from.min(stream.len())..];
            stream::find(window, last_after.as_bytes(), 0).map(drop)
        })
        .map_err(timeout)?;
    let stream = ctx.live.stream();
    let window = &stream[from.min(stream.len())..];
    let exact_required = ctx.build != "inbox";
    for (index, (key, name, sequence, critical)) in FAMILIES.iter().enumerate() {
        let (before, after) = marker(index);
        let arrival = classify(window, before.as_bytes(), sequence.as_bytes(), after.as_bytes());
        ctx.fact(key, arrival.to_string());
        if arrival == Arrival::NoText {
            ctx.failures.push(format!("{name}: the text around the probe did not arrive"));
        } else if *critical && exact_required {
            let build = ctx.build.clone();
            ctx.check(arrival.is_exact(), || {
                format!("{name} arrived {arrival} on the {build} build (spec §5.3: markers at their exact byte position)")
            });
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// z. without integration
// ---------------------------------------------------------------------------------------

/// The shell started without integration is usable, and the document claims nothing it did
/// not receive (spec §5.4 `NotIntegrated`, rule 6; §14.2 "with and without integration").
pub fn z_plain(ctx: &mut Ctx) -> Step {
    let info = ctx.live.session.info();
    // The suite turns integration off with a relative integration directory (fixture module
    // docs), which `plan_injection` refuses for every shell (WP M1-27): every shell gets no
    // plan and starts `NotAvailable`, exactly as specified. A plan whose files cannot be
    // placed (`NotPrepared`) or the refusal fallback (`AccessDenied`) is not that launch.
    let plain = matches!(info.launch, Some(LaunchPath::Plain(PlainReason::NotAvailable)));
    ctx.note("launch", format!("{:?}", info.launch));
    ctx.check(plain, || format!("launch {:?}", info.launch));
    ctx.check(info.verification == SessionVerification::Unavailable, || {
        format!("verification {:?}", info.verification)
    });
    ctx.live
        .wait_doc("the shell's first output", true, |doc| {
            (!doc.rows_where(|row| !row.trim().is_empty()).is_empty()).then_some(())
        })
        .map_err(timeout)?;
    for word in ["plain-one", "plain-two"] {
        ctx.live.type_line(&format!("echo {word}")).map_err(timeout)?;
        ctx.live
            .wait_doc(&format!("the output {word}"), true, |doc| {
                (!rows_equal(doc, word).is_empty()).then_some(())
            })
            .map_err(timeout)?;
    }
    let doc = ctx.live.doc(true).map_err(timeout)?;
    ctx.check(doc.seg.phase == SegPhase::NotIntegrated, || format!("segmentation {:?}", doc.seg));
    let kinds: Vec<(BlockKind, Trust, BlockLifecycle)> =
        doc.blocks.iter().map(|block| (block.kind, block.trust, block.lifecycle)).collect();
    let claims = doc.blocks.iter().any(|block| block.text.is_some() || block.exit.is_some());
    ctx.check(
        doc.blocks.iter().all(|block| {
            block.kind == BlockKind::GenericOutput && block.trust == Trust::Unverified
        }) && !claims,
        || format!("blocks without integration: {kinds:?}, command claims: {claims}"),
    );
    ctx.note("blocks", kinds.len().to_string());
    Ok(())
}

//! Required behaviours of segmentation (WP M1-01 brief items 1–12), each traced to the spec
//! rule it covers: §5.4 states and rules 1–6, §5.5 items 3–5, §5.7, §17 scenarios E, F, L, M.

mod common;

use common::{A, B, C, D_BARE, Rig, command_line, cwd, d, diagnostics, opened, routed_to};
use console_blocks::{
    CommandMetaUpdate, IgnoreReason, Labeled, MarkerKind, MarkerTag, SegAction, SegDiagnostic,
    SegInput, SegLimits, SegPhase,
};
use console_domain::{BlockKind, BlockLifecycle, CommandStatus, ExitInfo, Trust};

use BlockKind::{Command, GenericOutput, Prompt, TerminalOutput};

fn ignored(marker: MarkerTag, reason: IgnoreReason, phase: SegPhase) -> Vec<SegDiagnostic> {
    vec![SegDiagnostic::MarkerIgnored { marker, reason, phase }]
}

/// Runs one whole command in the shell `aid`: prompt, typing, output, end.
fn run_command(rig: &mut Rig, aid: &str, verified: bool, exit: i32) {
    rig.marker_from(aid, verified, A);
    rig.output_mid_line(2);
    rig.marker_from(aid, verified, B);
    rig.output(3);
    rig.marker_from(aid, verified, C);
    rig.output(10);
    rig.marker_from(aid, verified, d(exit));
}

// ---- 1. NotIntegrated (spec §5.4 "Segmentation states") ---------------------------------------

#[test]
fn not_integrated_output_goes_to_generic_blocks_split_on_clear_and_idle() {
    let mut rig = Rig::new();
    assert_eq!(rig.phase(), SegPhase::NotIntegrated);

    let first = routed_to(&rig.output(10));
    assert_eq!(routed_to(&rig.output_mid_line(5)), first, "same block until a split");

    // ED 2: the block ends; history is kept and scrolls out of view.
    let actions = rig.feed(SegInput::Clear { scrollback: false });
    assert_eq!(
        actions,
        vec![
            SegAction::CloseBlock {
                id: first,
                lifecycle: BlockLifecycle::Finished,
                ends_without_newline: true,
            },
            SegAction::ScrollPromptToTop,
        ]
    );
    // ED 3 right after (as `clear` sends both): nothing is open, nothing happens.
    assert_eq!(rig.feed(SegInput::Clear { scrollback: true }), vec![]);

    let second = routed_to(&rig.output(3));
    assert_ne!(second, first, "a new block starts after a full clear");

    // ED 3 alone also splits.
    rig.feed(SegInput::Clear { scrollback: true });
    let third = routed_to(&rig.output(4));
    assert_ne!(third, second);

    // 30 min idle: the next output starts a new block.
    let actions = rig.feed(SegInput::IdleTimeout);
    assert_eq!(
        actions,
        vec![SegAction::CloseBlock {
            id: third,
            lifecycle: BlockLifecycle::Finished,
            ends_without_newline: false,
        }]
    );
    let fourth = routed_to(&rig.output(2));
    assert_ne!(fourth, third);

    // Only generic output, no command blocks, no invented metadata (spec §4.6).
    assert_eq!(rig.kinds(), vec![GenericOutput; 4]);
    for entry in rig.blocks() {
        assert_eq!(entry.envelope.parent, None);
        assert_eq!(entry.envelope.trust, Trust::Unverified);
        assert!(entry.command.is_none());
    }
    let bytes: Vec<u64> = rig.doc.blocks().map(|entry| entry.output_bytes).collect();
    assert_eq!(bytes, vec![15, 3, 4, 2]);
    assert_eq!(rig.phase(), SegPhase::NotIntegrated);
    assert_eq!(rig.seg.cwd(), None);
}

#[test]
fn idle_timeout_only_splits_while_not_integrated() {
    let mut rig = Rig::new();
    rig.marker(A);
    rig.output(2);
    assert_eq!(rig.feed(SegInput::IdleTimeout), vec![]);
    rig.marker(C);
    rig.output(2);
    assert_eq!(rig.feed(SegInput::IdleTimeout), vec![]);
    rig.marker(d(0));
    rig.output(2);
    assert_eq!(rig.feed(SegInput::IdleTimeout), vec![]);
    assert_eq!(rig.kinds(), vec![Prompt, Command, TerminalOutput, GenericOutput]);
}

#[test]
fn zero_length_output_routes_nothing_and_opens_nothing() {
    let mut rig = Rig::new();
    assert_eq!(rig.output(0), vec![]);
    assert!(rig.doc.is_empty());
}

// ---- 2. Integrated cycle (spec §5.4 states; rule 6) -------------------------------------------

#[test]
fn integrated_cycle_yields_prompt_command_output_then_next_prompt() {
    let mut rig = Rig::new();

    let actions = rig.marker(A);
    let prompt = opened(&actions)[0];
    assert_eq!(
        actions,
        vec![SegAction::OpenBlock {
            id: prompt,
            kind: Prompt,
            parent: None,
            trust: Trust::Verified
        }]
    );
    assert_eq!(rig.phase(), SegPhase::PromptStart);
    assert_eq!(routed_to(&rig.output_mid_line(2)), prompt);

    assert_eq!(rig.marker(B), vec![], "B changes the phase, not the document");
    assert_eq!(rig.phase(), SegPhase::Input);
    assert_eq!(routed_to(&rig.output(3)), prompt);

    let actions = rig.marker(C);
    let (command, output) = (opened(&actions)[0], opened(&actions)[1]);
    assert_eq!(
        actions,
        vec![
            SegAction::CloseBlock {
                id: prompt,
                lifecycle: BlockLifecycle::Finished,
                ends_without_newline: false,
            },
            SegAction::OpenBlock {
                id: command,
                kind: Command,
                parent: None,
                trust: Trust::Verified
            },
            SegAction::OpenBlock {
                id: output,
                kind: TerminalOutput,
                parent: Some(command),
                trust: Trust::Verified,
            },
        ]
    );
    assert_eq!(rig.phase(), SegPhase::Executing);
    assert_eq!(routed_to(&rig.output(6)), output);
    assert_eq!(
        rig.block(command).command.unwrap().status(BlockLifecycle::Active),
        CommandStatus::Running
    );

    let actions = rig.marker(d(0));
    assert_eq!(
        actions,
        vec![
            SegAction::CloseBlock {
                id: output,
                lifecycle: BlockLifecycle::Finished,
                ends_without_newline: false,
            },
            SegAction::SetCommandMeta {
                block: command,
                meta: CommandMetaUpdate::Exit(ExitInfo::Code(0)),
                trust: Trust::Verified,
            },
            SegAction::CloseBlock {
                id: command,
                lifecycle: BlockLifecycle::Finished,
                ends_without_newline: false,
            },
        ]
    );
    assert_eq!(rig.phase(), SegPhase::Finished);

    let next_prompt = opened(&rig.marker(A))[0];
    assert_eq!(rig.phase(), SegPhase::PromptStart);
    assert_eq!(rig.kinds(), vec![Prompt, Command, TerminalOutput, Prompt]);
    assert_ne!(next_prompt, prompt);
    assert_eq!(rig.block(prompt).output_bytes, 5);
    assert_eq!(rig.block(command).output_bytes, 0);
    assert_eq!(rig.block(output).output_bytes, 6);

    // No marker carried a command line or a cwd, so the command has neither (rule 6).
    let record = rig.block(command).command.unwrap();
    assert_eq!(record.command, None);
    assert_eq!(record.cwd, None);
    assert_eq!(record.exit, Some(Labeled { value: ExitInfo::Code(0), trust: Trust::Verified }));
    assert_eq!(record.status(BlockLifecycle::Finished), CommandStatus::Succeeded);
}

#[test]
fn metadata_exists_only_when_a_marker_carried_it() {
    let mut rig = Rig::new();

    // First cycle: cwd, command line, and exit code are all reported.
    rig.marker(A);
    rig.marker(cwd("/home/u/app"));
    rig.marker(B);
    rig.marker(command_line("cargo test"));
    rig.marker(C);
    rig.marker(d(101));

    // Second cycle: the shell reports nothing but boundaries, and `D` has no code.
    rig.marker(A);
    rig.marker(B);
    rig.marker(C);
    rig.marker(D_BARE);

    let commands = rig.of_kind(Command);
    assert_eq!(commands.len(), 2);

    let first = commands[0].command.clone().unwrap();
    assert_eq!(first.command, Some(Labeled { value: "cargo test".into(), trust: Trust::Verified }));
    assert!(!first.command_lossy);
    assert_eq!(first.cwd, Some(Labeled { value: "/home/u/app".into(), trust: Trust::Verified }));
    assert_eq!(first.exit.map(|exit| exit.value), Some(ExitInfo::Code(101)));
    assert_eq!(first.status(BlockLifecycle::Finished), CommandStatus::Failed);

    let second = commands[1].command.clone().unwrap();
    assert_eq!(second.command, None, "a command line never carries over to the next command");
    // The cwd is the shell's state and stays true until the shell reports another.
    assert_eq!(second.cwd.clone().map(|cwd| cwd.value), Some("/home/u/app".into()));
    assert_eq!(second.exit.map(|exit| exit.value), Some(ExitInfo::Unknown));
    assert_eq!(second.status(BlockLifecycle::Finished), CommandStatus::Unknown);
}

#[test]
fn command_line_may_arrive_right_after_output_start() {
    let mut rig = Rig::new();
    rig.marker(A);
    let command = opened(&rig.marker(C))[0];
    rig.marker(command_line("make"));
    assert_eq!(rig.block(command).command.unwrap().command.map(|c| c.value), Some("make".into()));
    // A second one for the same command is refused.
    assert_eq!(
        diagnostics(&rig.marker(command_line("make install"))),
        ignored(MarkerTag::CommandLine, IgnoreReason::AlreadySet, SegPhase::Executing)
    );
    assert_eq!(rig.block(command).command.unwrap().command.map(|c| c.value), Some("make".into()));
}

#[test]
fn output_start_does_not_need_input_start() {
    // Several integrations never send `B`.
    let mut rig = Rig::new();
    rig.marker(A);
    rig.output(4);
    rig.marker(C);
    rig.output(4);
    rig.marker(d(0));
    assert_eq!(rig.kinds(), vec![Prompt, Command, TerminalOutput]);
}

#[test]
fn cwd_reported_before_the_first_prompt_reaches_the_first_command() {
    let mut rig = Rig::new();
    rig.marker(cwd("C:\\src"));
    assert_eq!(rig.seg.cwd(), Some(Labeled { value: "C:\\src", trust: Trust::Verified }));
    assert!(rig.doc.is_empty(), "a cwd alone creates no block");
    rig.marker(A);
    rig.marker(C);
    let command = &rig.of_kind(Command)[0];
    assert_eq!(
        command.command.clone().unwrap().cwd,
        Some(Labeled { value: "C:\\src".into(), trust: Trust::Verified })
    );
}

// ---- 3. Trust (spec §5.4 rule 2) --------------------------------------------------------------

#[test]
fn unverified_markers_label_blocks_and_metadata_unverified() {
    let mut rig = Rig::new();
    rig.unverified(A);
    rig.unverified(cwd("/srv"));
    rig.unverified(command_line("whoami"));
    rig.unverified(C);
    rig.output(5);
    rig.unverified(d(0));
    rig.output(1);

    assert_eq!(rig.kinds(), vec![Prompt, Command, TerminalOutput, GenericOutput]);
    for entry in rig.blocks() {
        assert_eq!(entry.envelope.trust, Trust::Unverified, "{:?}", entry.envelope.kind);
    }
    let record = rig.of_kind(Command)[0].command.clone().unwrap();
    assert_eq!(record.command, Some(Labeled { value: "whoami".into(), trust: Trust::Unverified }));
    assert_eq!(record.cwd, Some(Labeled { value: "/srv".into(), trust: Trust::Unverified }));
    assert_eq!(record.exit, Some(Labeled { value: ExitInfo::Code(0), trust: Trust::Unverified }));
}

#[test]
fn verified_and_unverified_metadata_never_upgrade_each_other() {
    let mut rig = Rig::new();
    rig.marker(A);
    rig.marker(cwd("/verified"));

    // An unverified cwd does not replace the verified one.
    assert_eq!(
        diagnostics(&rig.unverified(cwd("/forged"))),
        ignored(MarkerTag::Cwd, IgnoreReason::WouldReplaceVerified, SegPhase::PromptStart)
    );
    assert_eq!(rig.seg.cwd(), Some(Labeled { value: "/verified", trust: Trust::Verified }));

    // An unverified command line waits for the command; the verified one replaces it,
    // value and label together; a later unverified one is refused.
    rig.unverified(command_line("forged before"));
    rig.marker(command_line("real"));
    assert_eq!(
        diagnostics(&rig.unverified(command_line("forged after"))),
        ignored(MarkerTag::CommandLine, IgnoreReason::WouldReplaceVerified, SegPhase::PromptStart)
    );
    let command = opened(&rig.marker(C))[0];
    assert_eq!(
        diagnostics(&rig.unverified(command_line("forged while running"))),
        ignored(MarkerTag::CommandLine, IgnoreReason::WouldReplaceVerified, SegPhase::Executing)
    );

    // An unverified `D` is not from this shell (ADR-008: an injected shell reports its
    // boundaries on the verified channel only), so it cannot end the verified command or
    // put an exit code on it.
    assert_eq!(
        diagnostics(&rig.unverified(d(1))),
        ignored(MarkerTag::CommandEnd, IgnoreReason::UnknownShell, SegPhase::Executing)
    );
    assert_eq!(rig.block(command).envelope.lifecycle, BlockLifecycle::Active);
    assert_eq!(rig.block(command).command.unwrap().exit, None);

    rig.marker(d(0));
    let entry = rig.block(command);
    assert_eq!(entry.envelope.trust, Trust::Verified);
    let record = entry.command.unwrap();
    assert_eq!(record.command, Some(Labeled { value: "real".into(), trust: Trust::Verified }));
    assert_eq!(record.cwd, Some(Labeled { value: "/verified".into(), trust: Trust::Verified }));
    assert_eq!(record.exit, Some(Labeled { value: ExitInfo::Code(0), trust: Trust::Verified }));
}

#[test]
fn an_unverified_marker_with_a_verified_shells_aid_cannot_touch_its_blocks() {
    // The remote shell's PID happens to equal the local shell's PID, or a program forges
    // the `aid`. The channel is part of a shell's identity (ADR-008), so nothing leaks.
    let mut rig = Rig::new();
    rig.marker_from("4242", true, A);
    rig.marker_from("4242", true, command_line("ssh host"));
    let ssh = opened(&rig.marker_from("4242", true, C))[0];

    for (kind, tag) in [
        (B, MarkerTag::InputStart),
        (C, MarkerTag::OutputStart),
        (d(0), MarkerTag::CommandEnd),
        (command_line("forged"), MarkerTag::CommandLine),
        (cwd("/forged"), MarkerTag::Cwd),
    ] {
        assert_eq!(
            diagnostics(&rig.marker_from("4242", false, kind)),
            ignored(tag, IgnoreReason::UnknownShell, SegPhase::Executing)
        );
    }
    assert_eq!(rig.block(ssh).envelope.lifecycle, BlockLifecycle::Active);

    // Its prompt start is a shell of its own: nested under `ssh`, unverified.
    let local_blocks = rig.doc.len();
    run_command(&mut rig, "4242", false, 7);
    assert_eq!(rig.seg.state().depth, 2);
    for entry in rig.blocks().split_off(local_blocks) {
        assert_eq!(entry.envelope.trust, Trust::Unverified, "{:?}", entry.envelope.kind);
        if entry.envelope.kind != TerminalOutput {
            assert_eq!(entry.envelope.parent, Some(ssh));
        }
    }
    assert_eq!(rig.block(ssh).envelope.lifecycle, BlockLifecycle::Active);

    // The verified shell's own end marker closes its command, with its own exit code.
    rig.marker_from("4242", true, d(0));
    let entry = rig.block(ssh);
    assert_eq!(entry.envelope.lifecycle, BlockLifecycle::Finished);
    let record = entry.command.unwrap();
    assert_eq!(record.command, Some(Labeled { value: "ssh host".into(), trust: Trust::Verified }));
    assert_eq!(record.exit, Some(Labeled { value: ExitInfo::Code(0), trust: Trust::Verified }));
    assert_eq!(rig.seg.state().depth, 1);
}

#[test]
fn interleaved_verified_and_unverified_streams_never_upgrade_trust() {
    // ssh inside an integrated shell (ADR-008): the local shell speaks on the verified
    // channel with its PID as `aid`; the remote shell speaks OSC 133 and OSC 7, here
    // without any `aid`. The two streams interleave for several commands.
    let mut rig = Rig::new();
    rig.marker_from("900", true, cwd("C:\\src"));
    rig.marker_from("900", true, A);
    rig.marker_from("900", true, B);
    rig.marker_from("900", true, command_line("ssh host"));
    let ssh = opened(&rig.marker_from("900", true, C))[0];
    let local_blocks = rig.doc.len();

    for exit in [0, 1, 2] {
        rig.unverified(A);
        rig.unverified(cwd("/home/remote"));
        rig.output_mid_line(2);
        rig.unverified(B);
        rig.unverified(command_line("make"));
        rig.unverified(C);
        rig.output(30);
        rig.unverified(d(exit));
    }
    // The remote shell reports a cwd; it describes the remote shell, never the local one.
    assert_eq!(rig.seg.cwd(), Some(Labeled { value: "/home/remote", trust: Trust::Unverified }));

    let remote = rig.blocks().split_off(local_blocks);
    assert_eq!(remote.iter().filter(|e| e.envelope.kind == Command).count(), 3);
    for entry in &remote {
        assert_eq!(entry.envelope.trust, Trust::Unverified, "{:?}", entry.envelope.kind);
        if let Some(record) = &entry.command {
            assert_eq!(entry.envelope.parent, Some(ssh));
            assert_eq!(record.command.as_ref().map(|c| c.trust), Some(Trust::Unverified));
            assert_eq!(record.cwd.as_ref().map(|c| c.trust), Some(Trust::Unverified));
            assert_eq!(record.exit.map(|e| e.trust), Some(Trust::Unverified));
        }
    }

    // Back in the local shell: verified again, with the local shell's own cwd.
    rig.marker_from("900", true, d(0));
    rig.marker_from("900", true, A);
    let next = opened(&rig.marker_from("900", true, C))[0];
    for id in [ssh, next] {
        let entry = rig.block(id);
        assert_eq!(entry.envelope.trust, Trust::Verified);
        assert_eq!(entry.envelope.parent, None);
        assert_eq!(
            entry.command.unwrap().cwd,
            Some(Labeled { value: "C:\\src".into(), trust: Trust::Verified })
        );
    }
    assert_eq!(
        rig.block(ssh).command.unwrap().exit,
        Some(Labeled { value: ExitInfo::Code(0), trust: Trust::Verified })
    );
}

#[test]
fn a_cwd_reported_early_on_another_channel_is_adopted_unverified() {
    let mut rig = Rig::new();
    rig.unverified(cwd("/somewhere"));
    rig.marker(A);
    assert_eq!(rig.seg.cwd(), Some(Labeled { value: "/somewhere", trust: Trust::Unverified }));
}

#[test]
fn unverified_metadata_keeps_its_label_inside_a_verified_block() {
    let mut rig = Rig::new();
    rig.marker(A);
    rig.unverified(command_line("claimed"));
    let command = opened(&rig.marker(C))[0];
    let entry = rig.block(command);
    assert_eq!(entry.envelope.trust, Trust::Verified);
    assert_eq!(
        entry.command.unwrap().command,
        Some(Labeled { value: "claimed".into(), trust: Trust::Unverified }),
        "a verified boundary does not make the text verified"
    );

    // While the command runs, a verified value may replace the unverified one.
    rig.marker(command_line("actual"));
    assert_eq!(
        rig.block(command).command.unwrap().command,
        Some(Labeled { value: "actual".into(), trust: Trust::Verified })
    );
}

#[test]
fn remote_shell_blocks_are_labelled_unverified_scenario_l() {
    // Scenario L: an SSH session to a host with integration installed. The local shell is
    // verified; the remote shell's markers arrive in the byte stream without the nonce.
    let mut rig = Rig::new();
    rig.marker_from("local", true, A);
    rig.marker_from("local", true, command_line("ssh host"));
    let ssh = opened(&rig.marker_from("local", true, C))[0];
    rig.output(20);

    let local_blocks = rig.doc.len();
    run_command(&mut rig, "remote", false, 0);

    let remote = rig.blocks().split_off(local_blocks);
    assert_eq!(
        remote.iter().map(|e| e.envelope.kind).collect::<Vec<_>>(),
        vec![Prompt, Command, TerminalOutput]
    );
    for entry in &remote {
        assert_eq!(entry.envelope.trust, Trust::Unverified);
    }
    assert_eq!(remote[0].envelope.parent, Some(ssh));
    assert_eq!(remote[1].envelope.parent, Some(ssh));
    assert_eq!(
        remote[1].command.clone().unwrap().exit,
        Some(Labeled { value: ExitInfo::Code(0), trust: Trust::Unverified })
    );
    // The local command keeps its verified label.
    assert_eq!(rig.block(ssh).envelope.trust, Trust::Verified);
}

// ---- 4. Missing D and out-of-order markers (spec §5.4 rule 4) ---------------------------------

#[test]
fn missing_d_closes_command_interrupted_at_next_prompt() {
    let mut rig = Rig::new();
    rig.marker_from("7", true, A);
    let actions = rig.marker_from("7", true, C);
    let (command, output) = (opened(&actions)[0], opened(&actions)[1]);
    rig.output_mid_line(9);

    let actions = rig.marker_from("7", true, A);
    let prompt = opened(&actions)[0];
    assert_eq!(
        actions,
        vec![
            SegAction::CloseBlock {
                id: output,
                lifecycle: BlockLifecycle::Interrupted,
                ends_without_newline: true,
            },
            SegAction::SetCommandMeta {
                block: command,
                meta: CommandMetaUpdate::Exit(ExitInfo::Unknown),
                trust: Trust::Unverified,
            },
            SegAction::CloseBlock {
                id: command,
                lifecycle: BlockLifecycle::Interrupted,
                ends_without_newline: false,
            },
            SegAction::OpenBlock { id: prompt, kind: Prompt, parent: None, trust: Trust::Verified },
        ]
    );
    let record = rig.block(command).command.unwrap();
    assert_eq!(record.exit.map(|exit| exit.value), Some(ExitInfo::Unknown));
    assert_eq!(record.status(BlockLifecycle::Interrupted), CommandStatus::Interrupted);
    assert_eq!(rig.block(output).output_bytes, 9, "the output stays");
    assert_eq!(rig.phase(), SegPhase::PromptStart);
}

#[test]
fn out_of_order_markers_are_ignored_with_a_diagnostic_and_output_stays_visible() {
    use IgnoreReason::{DuplicateInputStart, NoCommand, NoPrompt};
    use SegPhase::{Executing, Finished, Input, NotIntegrated};

    let mut rig = Rig::new();
    // Each of these must produce exactly one diagnostic and no document change.
    let expect = |rig: &mut Rig, kind: MarkerKind, tag, reason, phase| {
        let before = rig.blocks();
        assert_eq!(
            rig.marker(kind),
            vec![SegAction::Diagnostic(SegDiagnostic::MarkerIgnored {
                marker: tag,
                reason,
                phase
            })]
        );
        assert_eq!(rig.blocks(), before);
        rig.output(1);
    };

    // Before any prompt: `C`, `D`, `B` have nothing to act on.
    expect(&mut rig, C, MarkerTag::OutputStart, NoPrompt, NotIntegrated);
    expect(&mut rig, d(0), MarkerTag::CommandEnd, NoCommand, NotIntegrated);
    expect(&mut rig, B, MarkerTag::InputStart, NoPrompt, NotIntegrated);
    expect(&mut rig, command_line("x"), MarkerTag::CommandLine, NoCommand, NotIntegrated);
    assert_eq!(rig.phase(), NotIntegrated, "only `A` starts integration");

    rig.marker(A);
    rig.marker(B);
    expect(&mut rig, B, MarkerTag::InputStart, DuplicateInputStart, Input);

    rig.marker(C);
    expect(&mut rig, C, MarkerTag::OutputStart, NoPrompt, Executing);
    expect(&mut rig, B, MarkerTag::InputStart, NoPrompt, Executing);

    rig.marker(d(0));
    expect(&mut rig, d(0), MarkerTag::CommandEnd, NoCommand, Finished);
    expect(&mut rig, C, MarkerTag::OutputStart, NoPrompt, Finished);
    expect(&mut rig, B, MarkerTag::InputStart, NoPrompt, Finished);
    expect(&mut rig, command_line("x"), MarkerTag::CommandLine, NoCommand, Finished);

    // Every byte is still in the document.
    assert_eq!(rig.fed_bytes, 11);
    assert_eq!(rig.routed_bytes(), 11);
    assert_eq!(rig.kinds(), vec![GenericOutput, Prompt, Command, TerminalOutput, GenericOutput]);
    assert_eq!(rig.of_kind(Command).len(), 1, "ignored markers invent no commands");
}

#[test]
fn markers_from_an_unknown_shell_that_cannot_start_one_are_ignored() {
    let mut rig = Rig::new();
    rig.marker_from("1", true, A);
    for (kind, tag) in [
        (B, MarkerTag::InputStart),
        (C, MarkerTag::OutputStart),
        (d(1), MarkerTag::CommandEnd),
        (command_line("x"), MarkerTag::CommandLine),
        (cwd("/x"), MarkerTag::Cwd),
    ] {
        assert_eq!(
            rig.marker_from("2", false, kind),
            vec![SegAction::Diagnostic(SegDiagnostic::MarkerIgnored {
                marker: tag,
                reason: IgnoreReason::UnknownShell,
                phase: SegPhase::PromptStart,
            })]
        );
    }
    assert_eq!(rig.kinds(), vec![Prompt]);
    assert_eq!(rig.seg.state().depth, 1);
}

#[test]
fn duplicate_prompt_start_reuses_an_untouched_prompt_block() {
    let mut rig = Rig::new();
    let prompt = opened(&rig.marker(A))[0];
    rig.marker(B);
    assert_eq!(
        rig.marker(A),
        vec![SegAction::Diagnostic(SegDiagnostic::MarkerIgnored {
            marker: MarkerTag::PromptStart,
            reason: IgnoreReason::DuplicatePromptStart,
            phase: SegPhase::PromptStart,
        })]
    );
    assert_eq!(rig.kinds(), vec![Prompt], "no empty block is left behind");

    // Once the prompt has content, `A` is a new prompt and therefore a new block.
    rig.output(3);
    let redrawn = opened(&rig.marker(A))[0];
    assert_ne!(redrawn, prompt);
    assert_eq!(rig.block(prompt).envelope.lifecycle, BlockLifecycle::Finished);
    assert_eq!(rig.kinds(), vec![Prompt, Prompt]);
}

// ---- 5. Output without trailing newline (spec §5.5 item 3, Scenario F) ------------------------

#[test]
fn output_without_trailing_newline_ends_the_block_and_the_next_prompt_is_a_new_block() {
    // Scenario F: `printf hello`.
    let mut rig = Rig::new();
    rig.marker(A);
    rig.output_mid_line(2);
    rig.marker(B);
    rig.output(13);
    let actions = rig.marker(C);
    let output = opened(&actions)[1];
    assert_eq!(routed_to(&rig.output_mid_line(5)), output, "`hello` is in the output block");

    let actions = rig.marker(d(0));
    assert_eq!(
        actions[0],
        SegAction::CloseBlock {
            id: output,
            lifecycle: BlockLifecycle::Finished,
            ends_without_newline: true,
        },
        "the block ends where the cursor is"
    );
    let entry = rig.block(output);
    assert_eq!(entry.output_bytes, 5);
    assert!(entry.ends_without_newline);

    let prompt = opened(&rig.marker(A))[0];
    assert_ne!(prompt, output);
    assert_eq!(routed_to(&rig.output_mid_line(2)), prompt, "the next prompt is a new block");
    assert_eq!(rig.block(output).output_bytes, 5, "the finished block is untouched");
    assert_eq!(rig.block(prompt).envelope.kind, Prompt);
}

#[test]
fn a_block_that_ends_at_column_zero_is_not_flagged() {
    let mut rig = Rig::new();
    rig.marker(A);
    let output = opened(&rig.marker(C))[1];
    rig.output_mid_line(3);
    rig.output(4);
    rig.marker(d(0));
    assert!(!rig.block(output).ends_without_newline);
}

// ---- 6. Output between commands (spec §5.5 item 5) --------------------------------------------

#[test]
fn output_between_commands_goes_to_generic_output() {
    let mut rig = Rig::new();
    rig.marker(A);
    rig.marker(C);
    rig.marker(d(0));

    // A background job prints after `D` and before the next `A`.
    let actions = rig.output(8);
    let generic = opened(&actions)[0];
    assert_eq!(
        actions[0],
        SegAction::OpenBlock {
            id: generic,
            kind: GenericOutput,
            parent: None,
            trust: Trust::Verified
        }
    );
    assert_eq!(routed_to(&rig.output(4)), generic);

    let actions = rig.marker(A);
    assert_eq!(
        actions[0],
        SegAction::CloseBlock {
            id: generic,
            lifecycle: BlockLifecycle::Finished,
            ends_without_newline: false,
        }
    );
    assert_eq!(rig.block(generic).output_bytes, 12);
    assert_eq!(rig.kinds(), vec![Prompt, Command, TerminalOutput, GenericOutput, Prompt]);
}

#[test]
fn output_while_editing_goes_to_the_prompt_block() {
    let mut rig = Rig::new();
    let prompt = opened(&rig.marker(A))[0];
    assert_eq!(routed_to(&rig.output_mid_line(2)), prompt, "prompt text");
    rig.marker(B);
    assert_eq!(routed_to(&rig.output_mid_line(6)), prompt, "typed input");
    assert_eq!(routed_to(&rig.output(30)), prompt, "a background job while editing");
    assert_eq!(rig.kinds(), vec![Prompt]);
    assert_eq!(rig.block(prompt).output_bytes, 38);
}

#[test]
fn cmd_style_cycle_without_output_start_keeps_output_in_prompt_blocks() {
    // cmd.exe: PROMPT emits `D`, `A`, cwd (OSC 9;9), prompt text, `B`. No `C`, no exit code
    // (spec §5.4 table, "Partial"), no `aid`, and only on the open channel (ADR-008).
    let mut rig = Rig::new();
    let cycle = |rig: &mut Rig, dir: &str| {
        rig.unverified(D_BARE);
        rig.unverified(A);
        rig.unverified(cwd(dir));
        rig.output_mid_line(8); // prompt text
        rig.unverified(B);
        rig.output(40); // typed line and the command's output
    };

    // The very first `D` has nothing to end.
    rig.unverified(D_BARE);
    assert_eq!(rig.phase(), SegPhase::NotIntegrated);
    rig.unverified(A);
    rig.unverified(cwd("C:\\"));
    rig.output_mid_line(8);
    rig.unverified(B);
    rig.output(40);
    assert_eq!(rig.phase(), SegPhase::Input);

    cycle(&mut rig, "C:\\src");
    cycle(&mut rig, "C:\\src\\app");

    // One prompt block per cycle, holding prompt, typed line, and output.
    assert_eq!(rig.kinds(), vec![Prompt; 3]);
    let blocks = rig.blocks();
    assert_eq!(blocks[0].envelope.lifecycle, BlockLifecycle::Finished);
    assert_eq!(blocks[1].envelope.lifecycle, BlockLifecycle::Finished);
    assert_eq!(blocks[2].envelope.lifecycle, BlockLifecycle::Active);
    for entry in &blocks {
        assert_eq!(entry.output_bytes, 48);
        assert_eq!(entry.envelope.trust, Trust::Unverified);
        assert!(entry.command.is_none(), "no command block and no exit code are invented");
    }
    // The cwd is known for the shell even though no command block carries it.
    assert_eq!(rig.seg.cwd(), Some(Labeled { value: "C:\\src\\app", trust: Trust::Unverified }));
}

#[test]
fn an_exit_code_with_no_command_to_attach_to_is_dropped_with_a_diagnostic() {
    let mut rig = Rig::new();
    let prompt = opened(&rig.marker(A))[0];
    rig.output(2);
    let actions = rig.marker(d(3));
    assert_eq!(
        actions,
        vec![
            SegAction::CloseBlock {
                id: prompt,
                lifecycle: BlockLifecycle::Finished,
                ends_without_newline: false,
            },
            SegAction::Diagnostic(SegDiagnostic::ExitCodeDropped),
        ]
    );
    assert_eq!(rig.phase(), SegPhase::Finished);
    assert!(rig.of_kind(Command).is_empty());
}

// ---- 7. Clear (spec §5.5 item 4, Scenario M) --------------------------------------------------

#[test]
fn clear_at_the_prompt_scrolls_and_deletes_nothing_scenario_m() {
    let mut rig = Rig::new();
    run_command(&mut rig, "1", true, 0);
    run_command(&mut rig, "1", true, 1);
    rig.marker_from("1", true, A);
    rig.output_mid_line(2);
    rig.marker_from("1", true, B);
    let before = rig.blocks();
    assert_eq!(before.len(), 7);

    // Ctrl-L: the line editor sends ED 2 (and often ED 3) while the prompt is open.
    assert_eq!(rig.feed(SegInput::Clear { scrollback: false }), vec![SegAction::ScrollPromptToTop]);
    assert_eq!(rig.feed(SegInput::Clear { scrollback: true }), vec![SegAction::ScrollPromptToTop]);

    // Earlier blocks are all still there, unchanged, and the prompt is still the active
    // region: the shell redraws into it.
    assert_eq!(rig.blocks(), before);
    assert_eq!(rig.doc.active_region().unwrap().envelope.kind, Prompt);
    assert_eq!(rig.phase(), SegPhase::Input);
}

#[test]
fn clear_between_commands_counts_as_at_the_prompt() {
    let mut rig = Rig::new();
    run_command(&mut rig, "1", true, 0);
    let generic = routed_to(&rig.output(5));
    let actions = rig.feed(SegInput::Clear { scrollback: false });
    assert_eq!(
        actions,
        vec![
            SegAction::CloseBlock {
                id: generic,
                lifecycle: BlockLifecycle::Finished,
                ends_without_newline: false,
            },
            SegAction::ScrollPromptToTop,
        ]
    );
    assert_eq!(rig.doc.len(), 4, "nothing is deleted");
}

#[test]
fn clear_during_a_command_clears_only_that_block() {
    let mut rig = Rig::new();
    run_command(&mut rig, "1", true, 0);
    rig.marker_from("1", true, A);
    let output = opened(&rig.marker_from("1", true, C))[1];
    rig.output(50);
    let before: Vec<_> = rig.blocks().into_iter().filter(|e| e.envelope.id != output).collect();

    assert_eq!(
        rig.feed(SegInput::Clear { scrollback: false }),
        vec![SegAction::ClearActiveScreen { block: output, scrollback: false }]
    );
    assert_eq!(
        rig.feed(SegInput::Clear { scrollback: true }),
        vec![SegAction::ClearActiveScreen { block: output, scrollback: true }]
    );

    let after: Vec<_> = rig.blocks().into_iter().filter(|e| e.envelope.id != output).collect();
    assert_eq!(after, before, "no other block is affected");
    assert_eq!(rig.block(output).envelope.lifecycle, BlockLifecycle::Active);
    assert_eq!(routed_to(&rig.output(5)), output, "the command keeps its block");
}

// ---- 8. Alt screen (spec §5.7, Scenario E) ----------------------------------------------------

#[test]
fn alt_screen_inside_a_command_yields_exactly_one_command_block_scenario_e() {
    // Scenario E: `nvim` in an integrated shell.
    let mut rig = Rig::new();
    rig.marker(A);
    rig.marker(command_line("nvim"));
    let actions = rig.marker(C);
    let (command, output) = (opened(&actions)[0], opened(&actions)[1]);
    rig.output(3);

    assert_eq!(
        rig.feed(SegInput::AltScreen { entered: true }),
        vec![SegAction::EnterAltScreen { command: Some(command) }]
    );
    assert!(rig.seg.state().alt_screen);
    assert_eq!(rig.phase(), SegPhase::Executing);
    let blocks_before = rig.doc.len();
    for _ in 0..50 {
        assert_eq!(rig.output(4000), vec![SegAction::RouteAltScreen { len: 4000 }]);
    }
    // ED 2 inside the alt screen belongs to the alt screen.
    assert_eq!(rig.feed(SegInput::Clear { scrollback: false }), vec![]);
    assert_eq!(rig.doc.len(), blocks_before, "no blocks for intermediate frames");

    assert_eq!(rig.feed(SegInput::AltScreen { entered: false }), vec![SegAction::LeaveAltScreen]);
    assert_eq!(routed_to(&rig.output(2)), output, "the same command block continues");
    rig.marker(d(0));
    rig.marker(A);

    assert_eq!(rig.kinds(), vec![Prompt, Command, TerminalOutput, Prompt]);
    let commands = rig.of_kind(Command);
    assert_eq!(commands.len(), 1, "exactly one command block for nvim");
    let record = commands[0].command.clone().unwrap();
    assert_eq!(record.command.clone().map(|c| c.value), Some("nvim".into()));
    assert_eq!(record.status(commands[0].envelope.lifecycle), CommandStatus::Succeeded);
    assert!(record.ended_at.unwrap() > record.started_at, "the invocation's duration is known");
    assert_eq!(rig.block(output).output_bytes, 5, "TUI frames are not stored in the block");
    assert_eq!(rig.doc.alt_screen_bytes(), 200_000);
}

#[test]
fn alt_screen_without_integration_keeps_the_generic_block() {
    let mut rig = Rig::new();
    let block = routed_to(&rig.output(4));
    assert_eq!(
        rig.feed(SegInput::AltScreen { entered: true }),
        vec![SegAction::EnterAltScreen { command: None }]
    );
    assert_eq!(rig.output(500), vec![SegAction::RouteAltScreen { len: 500 }]);
    assert_eq!(rig.feed(SegInput::AltScreen { entered: false }), vec![SegAction::LeaveAltScreen]);
    assert_eq!(routed_to(&rig.output(3)), block);
    assert_eq!(rig.kinds(), vec![GenericOutput]);
    assert_eq!(rig.block(block).output_bytes, 7);
    assert_eq!(rig.phase(), SegPhase::NotIntegrated);
}

#[test]
fn redundant_alt_screen_toggles_are_ignored_with_a_diagnostic() {
    let mut rig = Rig::new();
    assert_eq!(
        rig.feed(SegInput::AltScreen { entered: false }),
        vec![SegAction::Diagnostic(SegDiagnostic::AltScreenToggleIgnored { entered: false })]
    );
    rig.feed(SegInput::AltScreen { entered: true });
    assert_eq!(
        rig.feed(SegInput::AltScreen { entered: true }),
        vec![SegAction::Diagnostic(SegDiagnostic::AltScreenToggleIgnored { entered: true })]
    );
    assert!(rig.seg.state().alt_screen);
}

#[test]
fn markers_relayed_through_the_alt_screen_cannot_start_a_shell_context() {
    // A terminal multiplexer on the alt screen passes an inner shell's markers through.
    let mut rig = Rig::new();
    rig.marker_from("1", true, A);
    rig.marker_from("1", true, C);
    rig.feed(SegInput::AltScreen { entered: true });
    let before = rig.blocks();

    let actions = rig.marker_from("inner", false, A);
    assert_eq!(
        actions,
        vec![SegAction::Diagnostic(SegDiagnostic::MarkerIgnored {
            marker: MarkerTag::PromptStart,
            reason: IgnoreReason::AltScreenActive,
            phase: SegPhase::Executing,
        })]
    );
    rig.marker_from("inner", false, C);
    rig.output(100);
    rig.marker_from("inner", false, d(0));
    assert_eq!(rig.blocks(), before, "no blocks for what happens inside the alt screen");
    assert_eq!(rig.seg.state().depth, 1);
}

#[test]
fn a_command_that_ends_without_leaving_the_alt_screen_still_closes() {
    // A crashed TUI leaves the terminal in the alt screen; the shell's markers still count.
    let mut rig = Rig::new();
    rig.marker(A);
    let command = opened(&rig.marker(C))[0];
    rig.feed(SegInput::AltScreen { entered: true });
    rig.marker(d(139));
    assert_eq!(rig.block(command).envelope.lifecycle, BlockLifecycle::Finished);
    assert_eq!(
        rig.block(command).command.unwrap().exit.map(|e| e.value),
        Some(ExitInfo::Code(139))
    );
    // Output keeps going to the alt screen until the terminal really leaves it.
    let prompt = opened(&rig.marker(A))[0];
    assert_eq!(rig.output(3), vec![SegAction::RouteAltScreen { len: 3 }]);
    rig.feed(SegInput::AltScreen { entered: false });
    assert_eq!(routed_to(&rig.output(3)), prompt);
}

// ---- 9. Nesting (spec §5.4 rule 3) ------------------------------------------------------------

#[test]
fn a_different_aid_during_a_command_nests_under_that_command() {
    let mut rig = Rig::new();
    rig.marker_from("100", true, A);
    let actions = rig.marker_from("100", true, C);
    let (outer, outer_output) = (opened(&actions)[0], opened(&actions)[1]);
    rig.output(5);

    // The inner shell's first prompt: the outer output region ends (one region is active
    // at a time) and the inner prompt opens under the outer command.
    let actions = rig.marker_from("200", true, A);
    let inner_prompt = opened(&actions)[0];
    assert_eq!(
        actions,
        vec![
            SegAction::CloseBlock {
                id: outer_output,
                lifecycle: BlockLifecycle::Finished,
                ends_without_newline: false,
            },
            SegAction::OpenBlock {
                id: inner_prompt,
                kind: Prompt,
                parent: Some(outer),
                trust: Trust::Verified,
            },
        ]
    );
    assert_eq!(rig.seg.state().depth, 2);
    assert_eq!(rig.phase(), SegPhase::PromptStart, "the innermost shell's phase is reported");
    assert_eq!(routed_to(&rig.output(2)), inner_prompt);

    let actions = rig.marker_from("200", true, C);
    let (inner, inner_output) = (opened(&actions)[0], opened(&actions)[1]);
    assert_eq!(rig.block(inner).envelope.parent, Some(outer));
    assert_eq!(rig.block(inner_output).envelope.parent, Some(inner));
    assert_eq!(routed_to(&rig.output(7)), inner_output);
    assert_eq!(rig.block(outer).envelope.lifecycle, BlockLifecycle::Active);
    assert_eq!(rig.depth_of(inner_output), 2);
}

#[test]
fn the_inner_shells_command_end_closes_inner_blocks_only() {
    let mut rig = Rig::new();
    rig.marker_from("100", true, A);
    let outer = opened(&rig.marker_from("100", true, C))[0];
    rig.marker_from("200", true, A);
    let inner = opened(&rig.marker_from("200", true, C))[0];
    rig.output(7);

    rig.marker_from("200", true, d(2));
    assert_eq!(rig.block(inner).envelope.lifecycle, BlockLifecycle::Finished);
    assert_eq!(rig.block(inner).command.unwrap().exit.map(|e| e.value), Some(ExitInfo::Code(2)));
    assert_eq!(rig.block(outer).envelope.lifecycle, BlockLifecycle::Active, "outer keeps running");
    assert_eq!(rig.block(outer).command.unwrap().exit, None);
    assert_eq!(rig.seg.state().depth, 2);

    // Output between the inner shell's commands stays under the outer command.
    let generic = routed_to(&rig.output(3));
    assert_eq!(rig.block(generic).envelope.kind, GenericOutput);
    assert_eq!(rig.block(generic).envelope.parent, Some(outer));
}

#[test]
fn the_outer_shells_command_end_closes_everything_nested_inside() {
    let mut rig = Rig::new();
    rig.marker_from("100", true, A);
    let outer = opened(&rig.marker_from("100", true, C))[0];
    rig.marker_from("200", false, A);
    // The inner shell runs `exit`: it announces the command and never reports its end.
    let actions = rig.marker_from("200", false, C);
    let (inner, inner_output) = (opened(&actions)[0], opened(&actions)[1]);
    rig.output(7);

    let actions = rig.marker_from("100", true, d(0));
    assert_eq!(
        actions,
        vec![
            SegAction::CloseBlock {
                id: inner_output,
                lifecycle: BlockLifecycle::Interrupted,
                ends_without_newline: false,
            },
            SegAction::SetCommandMeta {
                block: inner,
                meta: CommandMetaUpdate::Exit(ExitInfo::Unknown),
                trust: Trust::Unverified,
            },
            SegAction::CloseBlock {
                id: inner,
                lifecycle: BlockLifecycle::Interrupted,
                ends_without_newline: false,
            },
            SegAction::SetCommandMeta {
                block: outer,
                meta: CommandMetaUpdate::Exit(ExitInfo::Code(0)),
                trust: Trust::Verified,
            },
            SegAction::CloseBlock {
                id: outer,
                lifecycle: BlockLifecycle::Finished,
                ends_without_newline: false,
            },
        ]
    );
    assert_eq!(rig.seg.state().depth, 1);
    assert_eq!(rig.phase(), SegPhase::Finished);
    assert!(rig.blocks().iter().all(|entry| entry.envelope.lifecycle.is_closed()));

    // The next outer prompt is top-level again.
    let prompt = opened(&rig.marker_from("100", true, A))[0];
    assert_eq!(rig.block(prompt).envelope.parent, None);
}

#[test]
fn without_aid_a_conflicting_prompt_start_is_innermost_wins_and_unverified() {
    // A shell without `aid` is running a command and `A` arrives, also without `aid`: a
    // missing `D`, or a nested shell's prompt? Nobody can tell (spec §5.4 rule 3).
    let mut rig = Rig::new();
    rig.marker(A);
    let actions = rig.marker(C);
    let (command, output) = (opened(&actions)[0], opened(&actions)[1]);
    rig.output(4);

    let actions = rig.marker(A);
    let prompt = opened(&actions)[0];
    assert_eq!(
        actions,
        vec![
            SegAction::CloseBlock {
                id: output,
                lifecycle: BlockLifecycle::Interrupted,
                ends_without_newline: false,
            },
            SegAction::SetCommandMeta {
                block: command,
                meta: CommandMetaUpdate::Exit(ExitInfo::Unknown),
                trust: Trust::Unverified,
            },
            SegAction::CloseBlock {
                id: command,
                lifecycle: BlockLifecycle::Interrupted,
                ends_without_newline: false,
            },
            SegAction::Diagnostic(SegDiagnostic::AmbiguousPromptStart),
            SegAction::OpenBlock {
                id: prompt,
                kind: Prompt,
                parent: None,
                trust: Trust::Unverified
            },
        ],
        "the boundary is labelled unverified although its marker was verified"
    );
    // One flat context: the newest prompt owns it, nothing nests.
    assert_eq!(rig.seg.state().depth, 1);

    // The following clean cycle is verified again.
    let next = opened(&rig.marker(C))[0];
    assert_eq!(rig.block(next).envelope.trust, Trust::Verified);
}

#[test]
fn a_marker_without_aid_does_not_end_the_command_of_a_shell_with_aid() {
    // `cat` of a file containing OSC 133 sequences inside a verified shell.
    let mut rig = Rig::new();
    rig.marker_from("5", true, A);
    let command = opened(&rig.marker_from("5", true, C))[0];

    assert_eq!(
        diagnostics(&rig.unverified(d(0))),
        ignored(MarkerTag::CommandEnd, IgnoreReason::UnknownShell, SegPhase::Executing)
    );
    assert_eq!(rig.block(command).envelope.lifecycle, BlockLifecycle::Active);

    // An echoed `A` looks like a nested shell: it nests, unverified, and the real `D` of
    // the outer shell cleans it up.
    let echoed = opened(&rig.unverified(A))[0];
    assert_eq!(rig.block(echoed).envelope.parent, Some(command));
    assert_eq!(rig.block(echoed).envelope.trust, Trust::Unverified);
    rig.marker_from("5", true, d(0));
    assert_eq!(rig.block(command).envelope.lifecycle, BlockLifecycle::Finished);
    assert_eq!(
        rig.block(command).command.unwrap().exit,
        Some(Labeled { value: ExitInfo::Code(0), trust: Trust::Verified })
    );
    assert_eq!(rig.seg.state().depth, 1);
}

#[test]
fn metadata_without_aid_goes_to_the_innermost_shell_and_is_labelled() {
    // OSC 7 cannot carry an `aid`. The innermost shell has one, so the attribution is a
    // guess and the value is labelled unverified even when its marker was verified.
    let mut rig = Rig::new();
    rig.marker_from("5", true, A);
    rig.marker(cwd("/guessed"));
    assert_eq!(rig.seg.cwd(), Some(Labeled { value: "/guessed", trust: Trust::Unverified }));
    rig.marker_from("5", true, cwd("/known"));
    assert_eq!(rig.seg.cwd(), Some(Labeled { value: "/known", trust: Trust::Verified }));
}

#[test]
fn a_shell_started_at_a_prompt_gets_sibling_blocks_and_the_outer_shell_resumes() {
    // cmd.exe (no `C`, no `aid`) starts PowerShell; later PowerShell exits.
    let mut rig = Rig::new();
    rig.unverified(A);
    rig.unverified(B);
    let cmd_prompt = routed_to(&rig.output(20)); // "pwsh" and its banner

    let actions = rig.marker_from("pwsh", true, A);
    let pwsh_prompt = opened(&actions)[0];
    assert_eq!(
        actions,
        vec![
            SegAction::CloseBlock {
                id: cmd_prompt,
                lifecycle: BlockLifecycle::Finished,
                ends_without_newline: false,
            },
            SegAction::OpenBlock {
                id: pwsh_prompt,
                kind: Prompt,
                parent: None,
                trust: Trust::Verified,
            },
        ],
        "nothing to nest under: the inner shell's blocks are siblings"
    );
    assert_eq!(rig.seg.state().depth, 2);
    rig.marker_from("pwsh", true, C);
    rig.marker_from("pwsh", true, d(0));
    rig.marker_from("pwsh", true, A);
    let exit_command = opened(&rig.marker_from("pwsh", true, C))[0]; // `exit`

    // cmd's next prompt sequence: `D` resumes the outer shell and closes what the inner
    // shell left open; `A` opens cmd's next prompt.
    rig.unverified(D_BARE);
    assert_eq!(rig.seg.state().depth, 1);
    assert_eq!(rig.block(exit_command).envelope.lifecycle, BlockLifecycle::Interrupted);
    let cmd_next = opened(&rig.unverified(A))[0];
    assert_eq!(rig.block(cmd_next).envelope.trust, Trust::Unverified);
    assert_eq!(rig.block(exit_command).envelope.trust, Trust::Verified);

    assert_eq!(
        rig.kinds(),
        vec![Prompt, Prompt, Command, TerminalOutput, Prompt, Command, TerminalOutput, Prompt]
    );
    for entry in rig.blocks() {
        if entry.envelope.kind != TerminalOutput {
            assert_eq!(entry.envelope.parent, None);
        }
    }
}

#[test]
fn a_forged_prompt_start_at_a_verified_prompt_does_not_break_the_cycle() {
    let mut rig = Rig::new();
    rig.marker_from("5", true, A);
    rig.marker_from("5", true, B);
    rig.output(4);

    // A background job prints an `A`.
    let forged = opened(&rig.unverified(A))[0];
    assert_eq!(rig.block(forged).envelope.trust, Trust::Unverified);
    rig.output(2);

    // The real shell carries on: its `C` closes the forged context and starts the command.
    let actions = rig.marker_from("5", true, C);
    let command = opened(&actions)[0];
    assert_eq!(rig.block(forged).envelope.lifecycle, BlockLifecycle::Finished);
    assert_eq!(rig.block(command).envelope.trust, Trust::Verified);
    assert_eq!(rig.seg.state().depth, 1);
    rig.marker_from("5", true, d(0));
    assert_eq!(
        rig.block(command).command.unwrap().status(BlockLifecycle::Finished),
        CommandStatus::Succeeded
    );
}

#[test]
fn input_start_from_a_resumed_outer_shell_reopens_its_prompt_lazily() {
    let mut rig = Rig::new();
    rig.marker_from("5", true, A);
    rig.output(4);
    rig.unverified(A); // forged context on top
    assert_eq!(rig.seg.state().depth, 2);

    rig.marker_from("5", true, B);
    assert_eq!(rig.seg.state().depth, 1);
    assert_eq!(rig.phase(), SegPhase::Input);
    let reopened = routed_to(&rig.output(3));
    assert_eq!(rig.block(reopened).envelope.kind, Prompt);
    assert_eq!(rig.kinds(), vec![Prompt, Prompt, Prompt]);
}

// ---- 10. Session end --------------------------------------------------------------------------

#[test]
fn session_end_closes_every_open_block() {
    let mut rig = Rig::new();
    run_command(&mut rig, "1", true, 0);
    rig.marker_from("1", true, A);
    let actions = rig.marker_from("1", true, C);
    let (outer, outer_output) = (opened(&actions)[0], opened(&actions)[1]);
    rig.output(3);
    let inner_prompt = opened(&rig.marker_from("2", false, A))[0];
    rig.output(2);
    rig.feed(SegInput::AltScreen { entered: true });

    let actions = rig.feed(SegInput::SessionEnded);
    assert_eq!(
        actions,
        vec![
            SegAction::LeaveAltScreen,
            SegAction::CloseBlock {
                id: inner_prompt,
                lifecycle: BlockLifecycle::Finished,
                ends_without_newline: false,
            },
            SegAction::SetCommandMeta {
                block: outer,
                meta: CommandMetaUpdate::Exit(ExitInfo::Unknown),
                trust: Trust::Unverified,
            },
            SegAction::CloseBlock {
                id: outer,
                lifecycle: BlockLifecycle::Interrupted,
                ends_without_newline: false,
            },
        ]
    );
    assert!(rig.blocks().iter().all(|entry| entry.envelope.lifecycle.is_closed()));
    assert_eq!(rig.block(outer_output).envelope.lifecycle, BlockLifecycle::Finished);
    assert_eq!(
        rig.block(outer).command.unwrap().status(BlockLifecycle::Interrupted),
        CommandStatus::Interrupted
    );
    assert_eq!(rig.phase(), SegPhase::NotIntegrated);
    assert_eq!(rig.seg.state().depth, 0);
    assert!(rig.doc.active_region().is_none());
    assert!(rig.doc.alt_screen().is_none());
}

#[test]
fn session_end_interrupts_a_running_command_and_its_output() {
    let mut rig = Rig::new();
    rig.marker(A);
    let actions = rig.marker(C);
    let (command, output) = (opened(&actions)[0], opened(&actions)[1]);
    rig.output_mid_line(6);
    rig.feed(SegInput::SessionEnded);
    assert_eq!(rig.block(output).envelope.lifecycle, BlockLifecycle::Interrupted);
    assert!(rig.block(output).ends_without_newline);
    assert_eq!(rig.block(command).envelope.lifecycle, BlockLifecycle::Interrupted);
    assert_eq!(rig.block(command).command.unwrap().exit.map(|e| e.value), Some(ExitInfo::Unknown));
}

#[test]
fn session_end_closes_generic_output_and_late_output_is_still_routed() {
    let mut rig = Rig::new();
    let block = routed_to(&rig.output(5));
    rig.feed(SegInput::SessionEnded);
    assert_eq!(rig.block(block).envelope.lifecycle, BlockLifecycle::Finished);
    assert_eq!(rig.feed(SegInput::SessionEnded), vec![], "ending twice changes nothing");

    // Nothing should follow a session end, but if bytes do, they are not dropped.
    let late = routed_to(&rig.output(2));
    assert_ne!(late, block);
    assert_eq!(rig.routed_bytes(), 7);
}

// ---- 11. Limits (spec §5.4 rule 5) ------------------------------------------------------------

#[test]
fn oversized_and_control_laden_payloads_are_bounded() {
    let mut rig = Rig::new();
    rig.marker(A);

    // A cwd over 4 KiB is dropped: a truncated path would be a different path.
    assert_eq!(
        diagnostics(&rig.marker(cwd(&"d".repeat(4097)))),
        ignored(MarkerTag::Cwd, IgnoreReason::PayloadTooLong, SegPhase::PromptStart)
    );
    assert_eq!(rig.seg.cwd(), None);
    // Control characters never reach metadata.
    assert_eq!(
        diagnostics(&rig.marker(cwd("/home/\x1b]0;pwned\x07u\r\n"))),
        vec![SegDiagnostic::PayloadAltered { marker: MarkerTag::Cwd }]
    );
    assert_eq!(rig.seg.cwd().map(|c| c.value), Some("/home/]0;pwnedu"));

    // A command line over 4 KiB is truncated and flagged as lossy.
    assert_eq!(
        diagnostics(&rig.marker(command_line(&"x".repeat(1_000_000)))),
        vec![SegDiagnostic::PayloadAltered { marker: MarkerTag::CommandLine }]
    );
    let command = opened(&rig.marker(C))[0];
    let record = rig.block(command).command.unwrap();
    assert_eq!(record.command.unwrap().value, "x".repeat(4096));
    assert!(record.command_lossy);
    rig.marker(d(0));

    // Control characters are stripped from command text, which is then also lossy.
    rig.marker(A);
    rig.marker(command_line("echo a\x1b[2J\necho\tb\u{9b}"));
    let command = opened(&rig.marker(C))[0];
    let record = rig.block(command).command.unwrap();
    assert_eq!(record.command.unwrap().value, "echo a[2Jechob");
    assert!(record.command_lossy);
    rig.marker(d(0));

    // Exactly at the limit: kept as is.
    rig.marker(A);
    rig.marker(command_line(&"y".repeat(4096)));
    let command = opened(&rig.marker(C))[0];
    let record = rig.block(command).command.unwrap();
    assert_eq!(record.command.unwrap().value.len(), 4096);
    assert!(!record.command_lossy);

    // Payloads made only of control characters carry nothing.
    assert_eq!(
        diagnostics(&rig.marker(cwd("\x07\x1b"))),
        ignored(MarkerTag::Cwd, IgnoreReason::EmptyPayload, SegPhase::Executing)
    );
}

#[test]
fn the_payload_limit_is_tunable() {
    let limits = SegLimits { max_payload_bytes: 8, ..SegLimits::default() };
    let mut rig = Rig::with_limits(limits);
    rig.marker(A);
    rig.marker(command_line("0123456789"));
    rig.marker(cwd("/too/long/path"));
    let command = opened(&rig.marker(C))[0];
    let record = rig.block(command).command.unwrap();
    assert_eq!(record.command.unwrap().value, "01234567");
    assert!(record.command_lossy);
    assert_eq!(record.cwd, None);
}

#[test]
fn nesting_depth_is_bounded() {
    let limits = SegLimits { max_nesting_depth: 3, ..SegLimits::default() };
    let mut rig = Rig::with_limits(limits);
    let mut commands = Vec::new();
    for aid in ["0", "1", "2"] {
        rig.marker_from(aid, false, A);
        commands.push(opened(&rig.marker_from(aid, false, C))[0]);
    }
    assert_eq!(rig.seg.state().depth, 3);

    // Fifty more shells, each "inside" the previous one's command.
    for n in 3..53 {
        let aid = n.to_string();
        let actions = rig.marker_from(&aid, false, A);
        assert!(
            diagnostics(&actions).contains(&SegDiagnostic::NestingLimitReached { limit: 3 }),
            "{actions:?}"
        );
        let prompt = *opened(&actions).last().unwrap();
        // The new shell took the innermost slot: still under the second shell's command.
        assert_eq!(rig.block(prompt).envelope.parent, Some(commands[1]));
        rig.marker_from(&aid, false, C);
        rig.output(1);
        assert_eq!(rig.seg.state().depth, 3);
    }

    // The replaced contexts' commands were closed, and no block is deeper than the bound.
    assert_eq!(rig.block(commands[2]).envelope.lifecycle, BlockLifecycle::Interrupted);
    let deepest = rig.blocks().iter().map(|e| rig.depth_of(e.envelope.id)).max().unwrap();
    assert_eq!(deepest, 3);
    assert_eq!(rig.routed_bytes(), 50, "segmentation keeps working at the bound");
}

#[test]
fn a_depth_limit_of_zero_acts_as_one() {
    let limits = SegLimits { max_nesting_depth: 0, ..SegLimits::default() };
    let mut rig = Rig::with_limits(limits);
    rig.marker_from("a", true, A);
    rig.marker_from("a", true, C);
    rig.marker_from("b", true, A);
    assert_eq!(rig.seg.state().depth, 1);
    assert_eq!(rig.kinds(), vec![Prompt, Command, TerminalOutput, Prompt]);
    assert!(rig.blocks().iter().all(|entry| rig.depth_of(entry.envelope.id) <= 1));
}

#[test]
fn an_overlong_aid_is_ignored() {
    let mut rig = Rig::new();
    let long = "9".repeat(SegLimits::DEFAULT_MAX_AID_BYTES + 1);
    assert_eq!(
        diagnostics(&rig.marker_from(&long, true, A)),
        ignored(MarkerTag::PromptStart, IgnoreReason::AidTooLong, SegPhase::NotIntegrated)
    );
    assert!(rig.doc.is_empty());
    assert_eq!(rig.phase(), SegPhase::NotIntegrated);

    // At the limit it is accepted, and an empty `aid` means "absent".
    let at_limit = "9".repeat(SegLimits::DEFAULT_MAX_AID_BYTES);
    rig.marker_from(&at_limit, true, A);
    assert_eq!(rig.seg.state().depth, 1);
    let mut rig = Rig::new();
    rig.marker_from("", true, A);
    rig.marker(C);
    assert_eq!(rig.phase(), SegPhase::Executing);
}

// ---- 12. Presentation-only (spec §5.4 rule 1, §13.1) ------------------------------------------

#[test]
fn every_action_is_a_document_change() {
    // The match is exhaustive on purpose: adding an action variant fails to compile here
    // until someone confirms that it, too, only changes the document or its view.
    fn is_presentation_only(action: &SegAction) -> bool {
        match action {
            SegAction::OpenBlock { .. }
            | SegAction::RouteOutput { .. }
            | SegAction::RouteAltScreen { .. }
            | SegAction::CloseBlock { .. }
            | SegAction::SetCommandMeta { .. }
            | SegAction::EnterAltScreen { .. }
            | SegAction::LeaveAltScreen
            | SegAction::ScrollPromptToTop
            | SegAction::ClearActiveScreen { .. }
            | SegAction::Diagnostic(_) => true,
        }
    }
    let mut rig = Rig::new();
    let mut all = rig.unverified(A);
    all.extend(rig.unverified(command_line("rm -rf / # a marker can only label, never run")));
    all.extend(rig.unverified(C));
    all.extend(rig.unverified(d(0)));
    assert!(!all.is_empty());
    assert!(all.iter().all(is_presentation_only));
}

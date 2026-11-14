//! Required behaviours of segmentation (WP M1-01 brief items 1–12 and ADR-021), each traced
//! to the rule it covers: spec §5.4 states and rules 1–6, §5.5 items 3–5, §5.7, §17
//! scenarios E, F, L, M. The rule-to-test map is in the crate documentation.

mod common;

use common::{
    A, B, B_PROMPT_LEVEL, C, D_BARE, Rig, command_line, cwd, d, diagnostics, opened, routed_to,
};
use console_blocks::{
    CommandMetaUpdate, IgnoreReason, Labeled, MarkerKind, MarkerTag, SegAction, SegDiagnostic,
    SegInput, SegLimits, SegPhase,
};
use console_domain::{
    BlockId, BlockKind, BlockLifecycle, CommandStatus, DocumentId, ExitInfo, ResourceId, Trust,
};

use BlockKind::{Command, GenericOutput, Prompt, TerminalOutput};

fn ignored(marker: MarkerTag, reason: IgnoreReason, phase: SegPhase) -> Vec<SegDiagnostic> {
    vec![SegDiagnostic::MarkerIgnored { marker, reason, phase }]
}

fn close(id: BlockId, lifecycle: BlockLifecycle, ends_without_newline: bool) -> SegAction {
    SegAction::CloseBlock { id, lifecycle, ends_without_newline }
}

fn exit_meta(block: BlockId, exit: ExitInfo, trust: Trust) -> SegAction {
    SegAction::SetCommandMeta { block, meta: CommandMetaUpdate::Exit(exit), trust }
}

/// Runs one whole command in the shell `aid`: prompt, typing, output, end. It adds a Prompt
/// block (5 bytes), a Command block, and its TerminalOutput block (10 bytes).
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
    assert_eq!(
        rig.feed(SegInput::Clear { scrollback: false }),
        vec![close(first, BlockLifecycle::Finished, true), SegAction::ScrollPromptToTop]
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
    assert_eq!(
        rig.feed(SegInput::IdleTimeout),
        vec![close(third, BlockLifecycle::Finished, false)]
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
    rig.marker(A);
    assert_eq!(rig.output(0), vec![]);
    assert!(rig.doc.is_empty());
}

// ---- 2. Integrated cycle (spec §5.4 states; rule 6) -------------------------------------------

#[test]
fn integrated_cycle_yields_prompt_command_output_then_next_prompt() {
    let mut rig = Rig::new();

    // `A` starts the prompt; its block opens with the first byte of prompt text.
    assert_eq!(rig.marker(A), vec![]);
    assert_eq!(rig.phase(), SegPhase::PromptStart);
    let actions = rig.output_mid_line(2);
    let prompt = opened(&actions)[0];
    assert_eq!(
        actions,
        vec![
            SegAction::OpenBlock { id: prompt, kind: Prompt, parent: None, trust: Trust::Verified },
            SegAction::RouteOutput { block: prompt, len: 2 },
        ]
    );

    assert_eq!(rig.marker(B), vec![], "B changes the phase, not the document");
    assert_eq!(rig.phase(), SegPhase::Input);
    assert_eq!(routed_to(&rig.output(3)), prompt);

    let actions = rig.marker(C);
    let (command, output) = (opened(&actions)[0], opened(&actions)[1]);
    assert_eq!(
        actions,
        vec![
            close(prompt, BlockLifecycle::Finished, false),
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

    assert_eq!(
        rig.marker(d(0)),
        vec![
            close(output, BlockLifecycle::Finished, false),
            exit_meta(command, ExitInfo::Code(0), Trust::Verified),
            close(command, BlockLifecycle::Finished, false),
        ]
    );
    assert_eq!(rig.phase(), SegPhase::Finished);

    rig.marker(A);
    assert_eq!(rig.phase(), SegPhase::PromptStart);
    let next_prompt = routed_to(&rig.output_mid_line(2));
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

// ---- 3. Trust (spec §5.4 rule 2, ADR-008, ADR-021 §1) -----------------------------------------

#[test]
fn unverified_markers_label_blocks_and_metadata_unverified() {
    let mut rig = Rig::new();
    rig.unverified(A);
    rig.output_mid_line(2);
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
    // One verified shell, here even without `aid`. Open-channel markers cannot label
    // anything of it: not its cwd, not its command text, not its exit code.
    let mut rig = Rig::new();
    rig.marker(A);
    rig.marker(cwd("/verified"));
    assert_eq!(
        diagnostics(&rig.unverified(cwd("/forged"))),
        ignored(MarkerTag::Cwd, IgnoreReason::UnknownShell, SegPhase::PromptStart)
    );
    assert_eq!(rig.seg.cwd(), Some(Labeled { value: "/verified", trust: Trust::Verified }));

    assert_eq!(
        diagnostics(&rig.unverified(command_line("forged before"))),
        ignored(MarkerTag::CommandLine, IgnoreReason::UnknownShell, SegPhase::PromptStart)
    );
    rig.marker(command_line("real"));
    let command = opened(&rig.marker(C))[0];
    assert_eq!(
        diagnostics(&rig.unverified(command_line("forged while running"))),
        ignored(MarkerTag::CommandLine, IgnoreReason::UnknownShell, SegPhase::Executing)
    );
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
fn metadata_without_aid_is_a_guess_and_never_replaces_what_the_shell_itself_reported() {
    // A marker without `aid` on the verified channel, while the innermost verified shell
    // has one: the attribution is a guess, so the value is labelled unverified even though
    // its marker was verified, and it never replaces a value the shell reported itself.
    let mut rig = Rig::new();
    rig.marker_from("5", true, A);
    rig.marker(cwd("/guessed"));
    assert_eq!(rig.seg.cwd(), Some(Labeled { value: "/guessed", trust: Trust::Unverified }));
    rig.marker_from("5", true, cwd("/known"));
    assert_eq!(rig.seg.cwd(), Some(Labeled { value: "/known", trust: Trust::Verified }));
    assert_eq!(
        diagnostics(&rig.marker(cwd("/guessed again"))),
        ignored(MarkerTag::Cwd, IgnoreReason::WouldReplaceVerified, SegPhase::PromptStart)
    );

    rig.marker(command_line("claimed"));
    let command = opened(&rig.marker_from("5", true, C))[0];
    let entry = rig.block(command);
    assert_eq!(entry.envelope.trust, Trust::Verified);
    assert_eq!(
        entry.command.unwrap().command,
        Some(Labeled { value: "claimed".into(), trust: Trust::Unverified }),
        "a verified boundary does not make the text verified"
    );

    // The shell's own report replaces the guess, value and label together; after that a
    // guess is refused.
    rig.marker_from("5", true, command_line("actual"));
    assert_eq!(
        diagnostics(&rig.marker(command_line("claimed again"))),
        ignored(MarkerTag::CommandLine, IgnoreReason::WouldReplaceVerified, SegPhase::Executing)
    );
    let record = rig.block(command).command.unwrap();
    assert_eq!(record.command, Some(Labeled { value: "actual".into(), trust: Trust::Verified }));
    assert_eq!(record.cwd, Some(Labeled { value: "/known".into(), trust: Trust::Verified }));
}

#[test]
fn an_unverified_marker_never_closes_a_verified_command() {
    // The review's sequence, without any `aid`: U:A, V:A, V:C, U:D. The open-channel `D`
    // must not end the verified command, and the verified `D` must still deliver its code.
    let mut rig = Rig::new();
    rig.unverified(A);
    rig.output(3);
    rig.marker(A);
    let actions = rig.marker(C);
    let (command, output) = (opened(&actions)[0], opened(&actions)[1]);
    rig.output(4);

    for kind in [D_BARE, d(1), A, B, C] {
        rig.unverified(kind);
        rig.output(1);
        assert_eq!(rig.block(command).envelope.lifecycle, BlockLifecycle::Active);
        assert_eq!(rig.block(output).envelope.lifecycle, BlockLifecycle::Active);
        assert_eq!(rig.block(command).command.unwrap().exit, None);
    }

    // The open-channel shell that appeared inside the command (its `A`, `B`, `C` above)
    // is closed by the verified `D`, which then ends the verified command with its code.
    let nested = rig.of_kind(Command)[1].envelope.id;
    let exits: Vec<SegAction> = rig
        .marker(d(42))
        .into_iter()
        .filter(|action| matches!(action, SegAction::SetCommandMeta { .. }))
        .collect();
    assert_eq!(
        exits,
        vec![
            exit_meta(nested, ExitInfo::Unknown, Trust::Unverified),
            exit_meta(command, ExitInfo::Code(42), Trust::Verified),
        ]
    );
    let entry = rig.block(command);
    assert_eq!(entry.envelope.lifecycle, BlockLifecycle::Finished);
    assert_eq!(
        entry.command.unwrap().exit,
        Some(Labeled { value: ExitInfo::Code(42), trust: Trust::Verified })
    );
    assert!(rig.blocks().iter().all(|entry| entry.envelope.lifecycle.is_closed()));
    assert_eq!(rig.seg.state().depth, 1);
}

#[test]
fn an_unverified_marker_with_a_verified_shells_aid_cannot_touch_its_blocks() {
    // The remote shell's PID happens to equal the local shell's PID, or a program forges
    // the `aid`. The channel is part of a shell's identity (ADR-008), so nothing leaks.
    let mut rig = Rig::new();
    rig.marker_from("4242", true, A);
    rig.marker_from("4242", true, command_line("ssh host"));
    let actions = rig.marker_from("4242", true, C);
    let (ssh, ssh_output) = (opened(&actions)[0], opened(&actions)[1]);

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
    // Neither the verified command nor its output region was closed by any of that.
    assert_eq!(rig.block(ssh).envelope.lifecycle, BlockLifecycle::Active);
    assert_eq!(rig.block(ssh_output).envelope.lifecycle, BlockLifecycle::Active);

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
fn an_open_channel_cwd_reported_early_never_labels_a_verified_shell() {
    let mut rig = Rig::new();
    rig.unverified(cwd("/somewhere"));
    rig.marker(A);
    assert_eq!(rig.seg.cwd(), None);
    let command = opened(&rig.marker(C))[0];
    assert_eq!(rig.block(command).command.unwrap().cwd, None);
}

#[test]
fn a_verified_shell_takes_over_from_open_channel_contexts() {
    // Open-channel markers arrive before the injected shell's first prompt (a prompt theme
    // that prints OSC 133 itself, or startup noise). The verified shell does not nest
    // under them: verified contexts always sit below unverified ones (ADR-021 §1).
    let mut rig = Rig::new();
    rig.unverified(A);
    rig.output(4);
    let stray = opened(&rig.unverified(C))[0];
    assert_eq!(rig.phase(), SegPhase::Executing);

    rig.marker_from("77", true, A);
    assert_eq!(rig.seg.state().depth, 1);
    assert_eq!(rig.block(stray).envelope.lifecycle, BlockLifecycle::Interrupted);
    let command = opened(&rig.marker_from("77", true, C))[0];
    assert_eq!(rig.block(command).envelope.parent, None, "top level, not under the stray one");
    assert_eq!(rig.block(command).envelope.trust, Trust::Verified);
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

    assert_eq!(
        rig.marker_from("7", true, A),
        vec![
            close(output, BlockLifecycle::Interrupted, true),
            exit_meta(command, ExitInfo::Unknown, Trust::Unverified),
            close(command, BlockLifecycle::Interrupted, false),
        ]
    );
    let record = rig.block(command).command.unwrap();
    assert_eq!(record.exit.map(|exit| exit.value), Some(ExitInfo::Unknown));
    assert_eq!(record.status(BlockLifecycle::Interrupted), CommandStatus::Interrupted);
    assert_eq!(rig.block(output).output_bytes, 9, "the output stays");
    assert_eq!(rig.phase(), SegPhase::PromptStart);

    // With an `aid` there is no doubt whose prompt this is: it stays verified.
    let prompt = routed_to(&rig.output(2));
    assert_eq!(rig.block(prompt).envelope.kind, Prompt);
    assert_eq!(rig.block(prompt).envelope.trust, Trust::Verified);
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
    for verified in [true, false] {
        for (kind, tag) in
            [(B, MarkerTag::InputStart), (C, MarkerTag::OutputStart), (d(1), MarkerTag::CommandEnd)]
        {
            assert_eq!(
                rig.marker_from("2", verified, kind),
                vec![SegAction::Diagnostic(SegDiagnostic::MarkerIgnored {
                    marker: tag,
                    reason: IgnoreReason::UnknownShell,
                    phase: SegPhase::PromptStart,
                })]
            );
        }
    }
    assert_eq!(
        diagnostics(&rig.marker_from("2", true, command_line("x"))),
        ignored(MarkerTag::CommandLine, IgnoreReason::UnknownShell, SegPhase::PromptStart)
    );
    assert!(rig.doc.is_empty());
    assert_eq!(rig.seg.state().depth, 1);
}

#[test]
fn a_prompt_start_at_a_prompt_that_showed_nothing_is_a_duplicate() {
    let mut rig = Rig::new();
    rig.marker(A);
    rig.marker(B);
    assert_eq!(
        rig.marker(A),
        vec![SegAction::Diagnostic(SegDiagnostic::MarkerIgnored {
            marker: MarkerTag::PromptStart,
            reason: IgnoreReason::DuplicatePromptStart,
            phase: SegPhase::PromptStart,
        })]
    );
    assert!(rig.doc.is_empty());

    // Once the prompt has content, `A` is a new prompt and therefore a new block.
    let prompt = routed_to(&rig.output(3));
    assert_eq!(rig.marker(A), vec![close(prompt, BlockLifecycle::Finished, false)]);
    let redrawn = routed_to(&rig.output(3));
    assert_ne!(redrawn, prompt);
    assert_eq!(rig.kinds(), vec![Prompt, Prompt]);
}

#[test]
fn prompts_that_show_nothing_leave_no_block() {
    // ADR-021 §5: a storm of prompt markers cannot grow the document.
    let mut rig = Rig::new();
    for _ in 0..2_000 {
        rig.unverified(A);
        rig.unverified(B);
        rig.unverified(D_BARE);
        rig.marker(A);
        rig.marker(D_BARE);
    }
    assert!(rig.doc.is_empty(), "{} blocks", rig.doc.len());
    assert!(rig.seg.state().depth <= 2);

    // A prompt with no text that does lead to a command leaves just the command.
    rig.marker(A);
    rig.marker(C);
    rig.marker(d(0));
    assert_eq!(rig.kinds(), vec![Command, TerminalOutput]);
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
        close(output, BlockLifecycle::Finished, true),
        "the block ends where the cursor is"
    );
    let entry = rig.block(output);
    assert_eq!(entry.output_bytes, 5);
    assert!(entry.ends_without_newline);

    rig.marker(A);
    let prompt = routed_to(&rig.output_mid_line(2));
    assert_ne!(prompt, output, "the next prompt is a new block");
    assert_eq!(rig.block(prompt).envelope.kind, Prompt);
    assert_eq!(rig.block(output).output_bytes, 5, "the finished block is untouched");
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

    assert_eq!(rig.marker(A), vec![close(generic, BlockLifecycle::Finished, false)]);
    assert_eq!(rig.block(generic).output_bytes, 12);
    assert_eq!(rig.kinds(), vec![Command, TerminalOutput, GenericOutput]);
}

#[test]
fn output_while_editing_goes_to_the_prompt_block() {
    let mut rig = Rig::new();
    rig.marker(A);
    let prompt = routed_to(&rig.output_mid_line(2));
    rig.marker(B);
    assert_eq!(routed_to(&rig.output_mid_line(6)), prompt, "typed input");
    assert_eq!(routed_to(&rig.output(30)), prompt, "a background job while editing");
    assert_eq!(rig.kinds(), vec![Prompt]);
    assert_eq!(rig.block(prompt).output_bytes, 38);
}

#[test]
fn a_prompt_level_shell_gets_command_blocks_with_exit_unknown() {
    // cmd.exe (ADR-021 §2): its PROMPT emits `D`, `A`, cwd (OSC 9;9), the prompt text, and
    // `B`, on the open channel, without `aid`. It can report neither `C` nor an exit code,
    // so its `B` is declared prompt-level and starts the command.
    let mut rig = Rig::new();
    let cycle = |rig: &mut Rig, dir: &str| {
        rig.unverified(D_BARE);
        rig.unverified(A);
        rig.unverified(cwd(dir));
        rig.output_mid_line(8); // prompt text
        rig.unverified(B_PROMPT_LEVEL);
        rig.output(40); // the echoed command line and the command's output
    };

    cycle(&mut rig, "C:\\");
    assert_eq!(rig.phase(), SegPhase::Executing);
    cycle(&mut rig, "C:\\src");
    cycle(&mut rig, "C:\\src\\app");

    assert_eq!(
        rig.kinds(),
        [Prompt, Command, TerminalOutput].repeat(3),
        "a prompt block and a command block with its output region per cycle"
    );
    let blocks = rig.blocks();
    for (cycle, dir) in ["C:\\", "C:\\src", "C:\\src\\app"].into_iter().enumerate() {
        let (prompt, command, output) =
            (&blocks[cycle * 3], &blocks[cycle * 3 + 1], &blocks[cycle * 3 + 2]);
        assert_eq!(prompt.output_bytes, 8);
        assert_eq!(prompt.envelope.lifecycle, BlockLifecycle::Finished);
        assert_eq!(output.output_bytes, 40, "echoed command line and output");
        assert_eq!(output.envelope.parent, Some(command.envelope.id));
        for entry in [prompt, command, output] {
            assert_eq!(entry.envelope.trust, Trust::Unverified);
        }
        let record = command.command.clone().unwrap();
        assert_eq!(record.command, None, "command text is never inferred");
        assert_eq!(record.cwd, Some(Labeled { value: dir.into(), trust: Trust::Unverified }));
        if cycle < 2 {
            assert_eq!(command.envelope.lifecycle, BlockLifecycle::Finished);
            assert_eq!(record.exit.map(|exit| exit.value), Some(ExitInfo::Unknown));
            assert_eq!(record.status(BlockLifecycle::Finished), CommandStatus::Unknown);
        } else {
            assert_eq!(command.envelope.lifecycle, BlockLifecycle::Active);
            assert_eq!(record.exit, None);
        }
    }
}

#[test]
fn a_command_end_at_a_prompt_ends_the_prompt_block_and_invents_no_command() {
    // An empty line in a shell that does send `C`: `D` arrives with no command open.
    let mut rig = Rig::new();
    rig.marker(A);
    let prompt = routed_to(&rig.output(2));
    assert_eq!(
        rig.marker(d(3)),
        vec![
            close(prompt, BlockLifecycle::Finished, false),
            SegAction::Diagnostic(SegDiagnostic::ExitCodeDropped),
        ]
    );
    assert_eq!(rig.phase(), SegPhase::Finished);
    assert!(rig.of_kind(Command).is_empty());
}

// ---- 7. Clear (spec §5.5 item 4, Scenario M, ADR-021 §3) --------------------------------------

#[test]
fn clear_typed_as_a_command_scrolls_the_next_prompt_to_the_top_scenario_m() {
    // Scenario M with an integrated shell: `clear` (`Clear-Host`, `cls`) runs between `C`
    // and `D`. It clears the screen and draws nothing afterwards.
    let mut rig = Rig::new();
    run_command(&mut rig, "1", true, 0);
    run_command(&mut rig, "1", true, 1);
    let before = rig.blocks();

    rig.marker_from("1", true, A);
    rig.output_mid_line(2);
    rig.marker_from("1", true, B);
    rig.output(6);
    let actions = rig.marker_from("1", true, C);
    let (command, output) = (opened(&actions)[0], opened(&actions)[1]);

    // ED 2 and ED 3, with the cursor and mode sequences a pseudoconsole adds around them.
    rig.control_output(6);
    assert_eq!(
        rig.feed(SegInput::Clear { scrollback: false }),
        vec![SegAction::ClearActiveScreen { block: output, scrollback: false }]
    );
    rig.control_output(4);
    assert_eq!(
        rig.feed(SegInput::Clear { scrollback: true }),
        vec![SegAction::ClearActiveScreen { block: output, scrollback: true }]
    );
    rig.control_output(9);

    assert_eq!(
        rig.marker_from("1", true, d(0)),
        vec![
            close(output, BlockLifecycle::Finished, false),
            exit_meta(command, ExitInfo::Code(0), Trust::Verified),
            close(command, BlockLifecycle::Finished, false),
            SegAction::ScrollPromptToTop,
        ],
        "the next prompt starts at the top of the pane"
    );

    // Earlier blocks are all still there, unchanged, reachable by scrolling up.
    assert_eq!(rig.blocks()[..before.len()], before[..]);
    rig.marker_from("1", true, A);
    let prompt = routed_to(&rig.output_mid_line(2));
    assert_eq!(rig.block(prompt).envelope.kind, Prompt);
    assert_eq!(rig.doc.len(), before.len() + 4);
}

#[test]
fn a_clear_followed_by_more_output_only_clears_that_block() {
    // A redraw: the program clears and draws again. Not a clear at the prompt.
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
    let actions = rig.marker_from("1", true, d(0));
    assert!(!actions.contains(&SegAction::ScrollPromptToTop), "{actions:?}");
}

#[test]
fn a_command_without_its_end_marker_that_cleared_also_scrolls() {
    let mut rig = Rig::new();
    rig.marker_from("1", true, A);
    rig.marker_from("1", true, C);
    rig.feed(SegInput::Clear { scrollback: false });
    let actions = rig.marker_from("1", true, A);
    assert_eq!(actions.last(), Some(&SegAction::ScrollPromptToTop));
}

#[test]
fn clear_at_the_prompt_scrolls_and_deletes_nothing() {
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
    assert_eq!(rig.doc.innermost_region().unwrap().envelope.kind, Prompt);
    assert_eq!(rig.phase(), SegPhase::Input);
}

#[test]
fn clear_between_commands_counts_as_at_the_prompt() {
    let mut rig = Rig::new();
    run_command(&mut rig, "1", true, 0);
    let generic = routed_to(&rig.output(5));
    assert_eq!(
        rig.feed(SegInput::Clear { scrollback: false }),
        vec![close(generic, BlockLifecycle::Finished, false), SegAction::ScrollPromptToTop]
    );
    assert_eq!(rig.doc.len(), 4, "nothing is deleted");
}

#[test]
fn cls_in_a_prompt_level_shell_scrolls_too() {
    let mut rig = Rig::new();
    rig.unverified(A);
    rig.output_mid_line(8);
    rig.unverified(B_PROMPT_LEVEL);
    rig.output(5); // the echoed `cls`
    rig.feed(SegInput::Clear { scrollback: false });
    rig.control_output(3);
    assert_eq!(rig.unverified(D_BARE).last(), Some(&SegAction::ScrollPromptToTop));
}

// ---- 8. Alt screen (spec §5.7, Scenario E) ----------------------------------------------------

#[test]
fn alt_screen_inside_a_command_yields_exactly_one_command_block_scenario_e() {
    // Scenario E: `nvim` in an integrated shell.
    let mut rig = Rig::new();
    rig.marker(A);
    rig.output_mid_line(2);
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
    let actions = rig.marker(d(0));
    assert!(!actions.contains(&SegAction::ScrollPromptToTop), "the alt screen's clear is its own");
    rig.marker(A);
    rig.output_mid_line(2);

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

    assert_eq!(
        rig.marker_from("inner", false, A),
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
    rig.marker(A);
    assert_eq!(rig.output(3), vec![SegAction::RouteAltScreen { len: 3 }]);
    rig.feed(SegInput::AltScreen { entered: false });
    let prompt = routed_to(&rig.output(3));
    assert_eq!(rig.block(prompt).envelope.kind, Prompt);
}

// ---- 9. Nesting (spec §5.4 rule 3) ------------------------------------------------------------

#[test]
fn a_different_aid_during_a_command_nests_under_that_command() {
    let mut rig = Rig::new();
    rig.marker_from("100", true, A);
    let actions = rig.marker_from("100", true, C);
    let (outer, outer_output) = (opened(&actions)[0], opened(&actions)[1]);
    rig.output(5);

    // The inner shell's first prompt opens under the outer command. The outer output
    // region stays open underneath and receives nothing while the inner shell is there.
    assert_eq!(rig.marker_from("200", false, A), vec![]);
    assert_eq!(rig.seg.state().depth, 2);
    assert_eq!(rig.phase(), SegPhase::PromptStart, "the innermost shell's phase is reported");
    let actions = rig.output(2);
    let inner_prompt = opened(&actions)[0];
    assert_eq!(
        actions[0],
        SegAction::OpenBlock {
            id: inner_prompt,
            kind: Prompt,
            parent: Some(outer),
            trust: Trust::Unverified,
        }
    );
    assert_eq!(routed_to(&actions), inner_prompt);
    assert_eq!(rig.block(outer_output).envelope.lifecycle, BlockLifecycle::Active);
    assert_eq!(rig.doc.open_region_count(), 2);

    let actions = rig.marker_from("200", false, C);
    let (inner, inner_output) = (opened(&actions)[0], opened(&actions)[1]);
    assert_eq!(rig.block(inner).envelope.parent, Some(outer));
    assert_eq!(rig.block(inner_output).envelope.parent, Some(inner));
    assert_eq!(routed_to(&rig.output(7)), inner_output);
    assert_eq!(rig.block(outer).envelope.lifecycle, BlockLifecycle::Active);
    assert_eq!(rig.block(outer_output).output_bytes, 5);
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
    let actions = rig.marker_from("100", true, C);
    let (outer, outer_output) = (opened(&actions)[0], opened(&actions)[1]);
    rig.marker_from("200", false, A);
    // The inner shell runs `exit`: it announces the command and never reports its end.
    let actions = rig.marker_from("200", false, C);
    let (inner, inner_output) = (opened(&actions)[0], opened(&actions)[1]);
    rig.output(7);

    assert_eq!(
        rig.marker_from("100", true, d(0)),
        vec![
            close(inner_output, BlockLifecycle::Interrupted, false),
            exit_meta(inner, ExitInfo::Unknown, Trust::Unverified),
            close(inner, BlockLifecycle::Interrupted, false),
            close(outer_output, BlockLifecycle::Finished, false),
            exit_meta(outer, ExitInfo::Code(0), Trust::Verified),
            close(outer, BlockLifecycle::Finished, false),
        ]
    );
    assert_eq!(rig.seg.state().depth, 1);
    assert_eq!(rig.phase(), SegPhase::Finished);
    assert!(rig.blocks().iter().all(|entry| entry.envelope.lifecycle.is_closed()));

    // The next outer prompt is top-level again.
    rig.marker_from("100", true, A);
    let prompt = routed_to(&rig.output(2));
    assert_eq!(rig.block(prompt).envelope.parent, None);
}

#[test]
fn without_aid_a_conflicting_prompt_start_is_innermost_wins_and_unverified() {
    // A shell without `aid` is running a command and `A` arrives on the same channel, also
    // without `aid`: a missing `D`, or a nested shell's prompt? Nobody can tell (spec §5.4
    // rule 3).
    let mut rig = Rig::new();
    rig.marker(A);
    let actions = rig.marker(C);
    let (command, output) = (opened(&actions)[0], opened(&actions)[1]);
    rig.output(4);

    assert_eq!(
        rig.marker(A),
        vec![
            close(output, BlockLifecycle::Interrupted, false),
            exit_meta(command, ExitInfo::Unknown, Trust::Unverified),
            close(command, BlockLifecycle::Interrupted, false),
            SegAction::Diagnostic(SegDiagnostic::AmbiguousPromptStart),
        ]
    );
    // One flat context: the newest prompt owns it, nothing nests, and the boundary is
    // labelled unverified although its marker was verified.
    assert_eq!(rig.seg.state().depth, 1);
    let prompt = routed_to(&rig.output(2));
    assert_eq!(rig.block(prompt).envelope.trust, Trust::Unverified);
    assert_eq!(rig.block(prompt).envelope.parent, None);

    // The following clean cycle is verified again.
    let next = opened(&rig.marker(C))[0];
    assert_eq!(rig.block(next).envelope.trust, Trust::Verified);
}

#[test]
fn echoed_markers_inside_a_verified_command_nest_and_are_cleaned_up() {
    // `cat` of a file containing OSC 133 sequences inside a verified shell.
    let mut rig = Rig::new();
    rig.marker_from("5", true, A);
    let actions = rig.marker_from("5", true, C);
    let (command, output) = (opened(&actions)[0], opened(&actions)[1]);
    rig.output(10);

    assert_eq!(
        diagnostics(&rig.unverified(d(0))),
        ignored(MarkerTag::CommandEnd, IgnoreReason::UnknownShell, SegPhase::Executing)
    );
    // An echoed `A` looks like a nested shell: what follows is shown under the command,
    // labelled unverified. The verified output region is not closed by it.
    rig.unverified(A);
    let echoed = routed_to(&rig.output(6));
    assert_eq!(rig.block(echoed).envelope.parent, Some(command));
    assert_eq!(rig.block(echoed).envelope.trust, Trust::Unverified);
    assert_eq!(rig.block(output).envelope.lifecycle, BlockLifecycle::Active);
    assert_eq!(rig.block(command).envelope.lifecycle, BlockLifecycle::Active);

    rig.marker_from("5", true, d(0));
    assert_eq!(rig.block(command).envelope.lifecycle, BlockLifecycle::Finished);
    assert_eq!(
        rig.block(command).command.unwrap().exit,
        Some(Labeled { value: ExitInfo::Code(0), trust: Trust::Verified })
    );
    assert_eq!(rig.seg.state().depth, 1);
    assert_eq!(rig.routed_bytes(), 16, "all of the output is visible");
}

#[test]
fn a_shell_started_from_a_prompt_level_shell_nests_under_its_command() {
    // cmd.exe starts PowerShell with a manually installed integration (open channel, its
    // PID as `aid`); later PowerShell exits.
    let mut rig = Rig::new();
    rig.unverified(A);
    rig.output_mid_line(8);
    let actions = rig.unverified(B_PROMPT_LEVEL);
    let cmd_command = opened(&actions)[0];
    rig.output(20); // "pwsh" and its banner

    run_command(&mut rig, "pwsh", false, 0);
    rig.marker_from("pwsh", false, A);
    rig.output_mid_line(2);
    let exit_command = opened(&rig.marker_from("pwsh", false, C))[0]; // `exit`
    assert_eq!(rig.block(exit_command).envelope.parent, Some(cmd_command));
    assert_eq!(rig.seg.state().depth, 2);

    // cmd's next prompt sequence: its `D` closes what PowerShell left open, then its own
    // command, exit unknown.
    rig.unverified(D_BARE);
    assert_eq!(rig.seg.state().depth, 1);
    assert_eq!(rig.block(exit_command).envelope.lifecycle, BlockLifecycle::Interrupted);
    assert_eq!(rig.block(cmd_command).envelope.lifecycle, BlockLifecycle::Finished);
    assert_eq!(
        rig.block(cmd_command).command.unwrap().exit.map(|exit| exit.value),
        Some(ExitInfo::Unknown)
    );
    for entry in rig.blocks() {
        let top_level = entry.envelope.id == cmd_command || entry.envelope.kind == Prompt;
        if entry.envelope.parent.is_none() {
            assert!(top_level, "{:?}", entry.envelope.kind);
        }
    }
    assert_eq!(rig.of_kind(Command).len(), 3);
}

#[test]
fn a_new_shell_at_a_prompt_gets_sibling_blocks_and_the_outer_prompt_resumes() {
    // A forged `A` while a verified shell is at its prompt. There is no command to nest
    // under, so the forged context's blocks are siblings; the verified prompt block is not
    // closed and takes over again at the shell's next marker.
    let mut rig = Rig::new();
    rig.marker_from("5", true, A);
    let prompt = routed_to(&rig.output(4));

    rig.unverified(A);
    assert_eq!(rig.seg.state().depth, 2);
    let forged = routed_to(&rig.output(2));
    assert_eq!(rig.block(forged).envelope.trust, Trust::Unverified);
    assert_eq!(rig.block(forged).envelope.parent, None);
    assert_eq!(rig.block(prompt).envelope.lifecycle, BlockLifecycle::Active);

    assert_eq!(rig.marker_from("5", true, B), vec![close(forged, BlockLifecycle::Finished, false)]);
    assert_eq!(rig.seg.state().depth, 1);
    assert_eq!(rig.phase(), SegPhase::Input);
    assert_eq!(routed_to(&rig.output(3)), prompt, "the verified prompt block continues");
    assert_eq!(rig.block(prompt).output_bytes, 7);

    // Again, this time resolved by `C`: the cycle is intact.
    rig.unverified(A);
    rig.output(1);
    let command = opened(&rig.marker_from("5", true, C))[0];
    assert_eq!(rig.block(command).envelope.trust, Trust::Verified);
    assert_eq!(rig.block(prompt).envelope.lifecycle, BlockLifecycle::Finished);
    rig.marker_from("5", true, d(0));
    assert_eq!(
        rig.block(command).command.unwrap().status(BlockLifecycle::Finished),
        CommandStatus::Succeeded
    );
    assert_eq!(rig.kinds(), vec![Prompt, Prompt, Prompt, Command, TerminalOutput]);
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
    rig.marker_from("2", false, A);
    let inner_prompt = routed_to(&rig.output(2));
    rig.feed(SegInput::AltScreen { entered: true });

    assert_eq!(
        rig.feed(SegInput::SessionEnded),
        vec![
            SegAction::LeaveAltScreen,
            close(inner_prompt, BlockLifecycle::Finished, false),
            close(outer_output, BlockLifecycle::Interrupted, false),
            exit_meta(outer, ExitInfo::Unknown, Trust::Unverified),
            close(outer, BlockLifecycle::Interrupted, false),
        ]
    );
    assert!(rig.blocks().iter().all(|entry| entry.envelope.lifecycle.is_closed()));
    assert_eq!(
        rig.block(outer).command.unwrap().status(BlockLifecycle::Interrupted),
        CommandStatus::Interrupted
    );
    assert_eq!(rig.phase(), SegPhase::NotIntegrated);
    assert_eq!(rig.seg.state().depth, 0);
    assert!(rig.doc.innermost_region().is_none());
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

// ---- 11. Limits (spec §5.4 rule 5, ADR-021 §1, §4, §7) ----------------------------------------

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
    // Control characters never reach a path.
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
fn command_text_keeps_line_feeds_and_tabs_and_loses_other_controls() {
    // ADR-021 §4.
    let mut rig = Rig::new();
    let run = |rig: &mut Rig, text: &str| {
        rig.marker(A);
        let notes = diagnostics(&rig.marker(command_line(text)));
        let command = opened(&rig.marker(C))[0];
        rig.marker(d(0));
        (rig.block(command).command.unwrap(), notes)
    };

    // A multi-line command, with CR LF as PowerShell sends it: readable, and not lossy.
    let (record, notes) = run(&mut rig, "foreach ($f in $files) {\r\n\tWrite-Host $f\r\n}");
    assert_eq!(record.command.unwrap().value, "foreach ($f in $files) {\n\tWrite-Host $f\n}");
    assert!(!record.command_lossy);
    assert_eq!(notes, vec![]);

    // Escape sequences and other C0/C1 controls go, and the text is then flagged.
    let (record, notes) = run(&mut rig, "echo a\x1b[2J\necho\tb\u{9b}\x07\rc");
    assert_eq!(record.command.unwrap().value, "echo a[2J\necho\tbc");
    assert!(record.command_lossy);
    assert_eq!(notes, vec![SegDiagnostic::PayloadAltered { marker: MarkerTag::CommandLine }]);
}

#[test]
fn a_command_line_truncated_by_its_sender_is_lossy() {
    // ADR-008 / ADR-021 §7: the verified channel sends long command lines cut short, with a
    // flag.
    let mut rig = Rig::new();
    rig.marker(A);
    let kind = MarkerKind::CommandLine { text: "tar czf backup.tgz a b c".into(), truncated: true };
    assert_eq!(rig.marker(kind), vec![], "nothing was altered here");
    let command = opened(&rig.marker(C))[0];
    let record = rig.block(command).command.unwrap();
    assert_eq!(record.command.unwrap().value, "tar czf backup.tgz a b c");
    assert!(record.command_lossy);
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
        // The new shell took the innermost slot: still under the second shell's command.
        let command = opened(&rig.marker_from(&aid, false, C))[0];
        assert_eq!(rig.block(command).envelope.parent, Some(commands[1]));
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
fn the_nesting_bound_never_evicts_a_verified_shell() {
    // ADR-021 §1: not through the nesting bound either.
    let limits = SegLimits { max_nesting_depth: 2, ..SegLimits::default() };
    let mut rig = Rig::with_limits(limits);
    rig.marker_from("v1", true, A);
    let first = opened(&rig.marker_from("v1", true, C))[0];
    rig.marker_from("v2", true, A);
    let second = opened(&rig.marker_from("v2", true, C))[0];
    assert_eq!(rig.seg.state().depth, 2);

    // Both slots hold verified shells: an open-channel shell cannot take one.
    for n in 0..20 {
        assert_eq!(
            diagnostics(&rig.marker_from(&format!("u{n}"), false, A)),
            ignored(MarkerTag::PromptStart, IgnoreReason::NestingLimit, SegPhase::Executing)
        );
        rig.unverified(A);
        rig.output(1);
    }
    for id in [first, second] {
        assert_eq!(rig.block(id).envelope.lifecycle, BlockLifecycle::Active);
    }
    assert_eq!(rig.seg.state().depth, 2);

    // With a free slot, open-channel shells replace each other in it, never the verified
    // shell below; and a verified shell that needs the slot gets it.
    rig.marker_from("v2", true, d(0));
    rig.marker_from("v1", true, d(0));
    rig.marker_from("v1", true, A);
    let third = opened(&rig.marker_from("v1", true, C))[0];
    for n in 0..20 {
        rig.marker_from(&format!("u{n}"), false, A);
        rig.output(1);
        assert_eq!(rig.seg.state().depth, 2);
        assert_eq!(rig.block(third).envelope.lifecycle, BlockLifecycle::Active);
    }
    rig.marker_from("v3", true, A);
    let nested = opened(&rig.marker_from("v3", true, C))[0];
    assert_eq!(rig.block(nested).envelope.parent, Some(third));
    assert_eq!(rig.block(third).envelope.lifecycle, BlockLifecycle::Active);
    assert_eq!(rig.seg.state().depth, 2);
}

#[test]
fn a_depth_limit_of_zero_acts_as_one() {
    let limits = SegLimits { max_nesting_depth: 0, ..SegLimits::default() };
    let mut rig = Rig::with_limits(limits);
    rig.marker_from("a", true, A);
    rig.marker_from("a", true, C);
    rig.marker_from("b", true, A);
    assert_eq!(rig.seg.state().depth, 1);
    rig.marker_from("b", true, C);
    assert_eq!(rig.kinds(), vec![Command, TerminalOutput, Command, TerminalOutput]);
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

// ---- Document upkeep (ADR-021 §5, §6) ---------------------------------------------------------

#[test]
fn closed_blocks_can_be_evicted_while_the_session_continues() {
    let mut rig = Rig::new();
    for exit in 0..10 {
        run_command(&mut rig, "1", true, exit);
    }
    rig.marker_from("1", true, A);
    rig.output_mid_line(2);
    let running = opened(&rig.marker_from("1", true, C))[0];
    assert_eq!(rig.doc.len(), 33);

    // A retention policy drops the oldest finished blocks.
    let oldest: Vec<BlockId> =
        rig.blocks().iter().take(24).map(|entry| entry.envelope.id).collect();
    let mut evicted = 0;
    for id in oldest {
        // A command takes its output region with it, so that id may already be gone.
        if rig.doc.get(id).is_some() {
            evicted += rig.doc.evict(id).unwrap().len();
        }
    }
    assert_eq!(evicted, 24);
    assert_eq!(rig.doc.len(), 9);
    rig.doc.validate().unwrap();
    assert!(rig.doc.evict(running).is_err(), "live blocks stay");

    // The session carries on as if nothing happened.
    rig.output(10);
    rig.marker_from("1", true, d(0));
    run_command(&mut rig, "1", true, 0);
    assert_eq!(rig.doc.len(), 12);
    assert_eq!(rig.block(running).envelope.lifecycle, BlockLifecycle::Finished);
}

#[test]
fn the_same_inputs_and_ids_replay_to_the_same_document() {
    // ADR-021 §6: block ids come from the caller, so a recorded session replays exactly.
    let (document, session) = (DocumentId::new(), ResourceId::new());
    let play = |seed: u8| {
        let mut rig = Rig::replayable(SegLimits::default(), document, session, seed);
        rig.output(3);
        run_command(&mut rig, "1", true, 0);
        rig.marker_from("1", true, A);
        rig.marker_from("1", true, C);
        run_command(&mut rig, "2", false, 1);
        rig.feed(SegInput::Clear { scrollback: false });
        rig.feed(SegInput::SessionEnded);
        rig
    };
    let (first, second, other) = (play(7), play(7), play(8));
    assert!(first.doc.len() >= 8);
    assert_eq!(first.log, second.log, "identical actions, ids included");
    assert_eq!(first.blocks(), second.blocks(), "identical documents");
    assert_ne!(first.log, other.log, "the ids really come from the source");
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
    rig.unverified(A);
    rig.unverified(command_line("rm -rf / # a marker can only label, never run"));
    rig.unverified(C);
    rig.output(4);
    rig.unverified(d(0));
    assert!(rig.log.len() >= 6);
    assert!(rig.log.iter().all(is_presentation_only));
}

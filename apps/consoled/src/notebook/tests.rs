//! The notebook without I/O: plans in, document and kernel state out (spec §3.6, §4.5, §6.6,
//! §6.7, §10.4; the order rules of the store's documentation).

use std::time::Duration;

use console_domain::document::{CellKind, SystemNotice};
use console_domain::env::ExecEnv;
use console_domain::ids::{CellId, DocumentId, KernelSessionId, ProfileId, RunId, SurfaceId};
use console_domain::kernel::{
    FailureReason, KernelExit, KernelLevel, KernelState, LaunchSpec, LostReason, Profile,
    TerminalSize,
};
use console_domain::output::{LogicalLine, OutputSize, OutputSource, StyledText};
use console_domain::run::RunStatus;
use console_domain::time::Timestamp;
use console_domain::workspace::Surface;
use console_protocol::client::pb;
use console_protocol::common::ErrorCode;
use console_protocol::host::{HostCommand, HostEvent, HostStatus, OutputStream};
use console_store::StreamSize;

use super::*;
use crate::storage::{Commit, Step, Write};

type Request = pb::client_message::Body;

/// The host protocol of the hosts in these tests: with the fallback to Raw level.
// The newest host protocol a daemon of this build negotiates (`host::DAEMON_SUPPORTED`).
const HOST: console_protocol::ProtocolVersion = console_protocol::host::V1_2;

fn at(ms: u64) -> Now {
    Now { wall: Timestamp(ms), mono: tokio::time::Instant::now() }
}

/// A notebook with one surface of a profile at `level`.
fn notebook(level: KernelLevel) -> (Notebook, SurfaceId, DocumentId) {
    let mut notebook = Notebook::new(Tunables::default());
    let launch = LaunchSpec {
        env: ExecEnv::Host,
        program: "kernel".into(),
        args: Vec::new(),
        cwd: None,
        env_overrides: Vec::new(),
        level,
    };
    let profile = Profile { id: ProfileId::new(), name: "Shell".into(), launch };
    let surface = Surface::new(SurfaceId::new(), "Shell".into(), DocumentId::new(), profile.id)
        .expect("a valid surface");
    notebook.profiles.insert(profile.id, profile);
    let (id, document) = (surface.id, surface.document);
    notebook.documents.insert(document, Document::new(document, id));
    notebook.surfaces.insert(id, surface);
    (notebook, id, document)
}

fn size() -> TerminalSize {
    TerminalSize::new(80, 24).expect("a valid size")
}

fn fresh(kernel: KernelSessionId) -> HostStatus {
    HostStatus {
        kernel_session: kernel,
        launched: false,
        next_seq: 1,
        size: size(),
        run: None,
        last_input_seq: 0,
    }
}

fn line(text: &str) -> LogicalLine {
    LogicalLine::segment(
        StyledText::plain(text).expect("plain text"),
        text.chars().count() as u32,
        false,
    )
}

fn commands(plan: &Plan) -> Vec<HostCommand> {
    effects(plan)
        .into_iter()
        .filter_map(|effect| match effect {
            Effect::Host { request: HostRequest::Command(command), .. } => Some(command.clone()),
            _ => None,
        })
        .collect()
}

fn effects(plan: &Plan) -> Vec<&Effect> {
    plan.steps()
        .iter()
        .flat_map(|step| match step {
            Step::Effects(effects) => effects.iter().collect(),
            _ => Vec::new(),
        })
        .collect()
}

fn commits(plan: &Plan) -> Vec<&Commit> {
    plan.steps()
        .iter()
        .filter_map(|step| match step {
            Step::Commit(commit) if !commit.is_empty() => Some(commit),
            _ => None,
        })
        .collect()
}

fn deltas(plan: &Plan) -> Vec<&console_domain::document::Delta> {
    commits(plan)
        .into_iter()
        .flat_map(|commit| commit.writes.iter())
        .filter_map(|write| match write {
            Write::Delta(delta) => Some(delta),
            _ => None,
        })
        .collect()
}

fn durable(plan: &Plan) -> Vec<(u64, u64)> {
    effects(plan)
        .into_iter()
        .filter_map(|effect| match effect {
            Effect::Host { request: HostRequest::Durable { seq, credit }, .. } => {
                Some((*seq, *credit))
            }
            _ => None,
        })
        .collect()
}

/// The output credit returned ahead of an acknowledgement (ADR-114).
fn credits(plan: &Plan) -> Vec<u64> {
    effects(plan)
        .into_iter()
        .filter_map(|effect| match effect {
            Effect::Host { request: HostRequest::Credit { credit }, .. } => Some(*credit),
            _ => None,
        })
        .collect()
}

/// The kinds of the plan's steps, in order.
fn step_kinds(plan: &Plan) -> Vec<&'static str> {
    plan.steps()
        .iter()
        .map(|step| match step {
            Step::Append { .. } => "append",
            Step::Write { .. } => "write",
            Step::Commit(commit) if commit.is_empty() => "empty commit",
            Step::Commit(_) => "commit",
            Step::Effects(_) => "effects",
            Step::Read(_) => "read",
            Step::AssetPart { .. } => "asset part",
            Step::AssetDrop(_) => "asset drop",
        })
        .collect()
}

/// Index of the first step that is a commit holding a write `matches` finds, and of the first
/// effect step holding a command `command` finds.
fn step_of(plan: &Plan, matches: impl Fn(&Write) -> bool) -> Option<usize> {
    plan.steps().iter().position(|step| match step {
        Step::Commit(commit) => commit.writes.iter().any(&matches),
        _ => false,
    })
}

fn effect_step_of(plan: &Plan, matches: impl Fn(&HostCommand) -> bool) -> Option<usize> {
    plan.steps().iter().position(|step| match step {
        Step::Effects(effects) => effects.iter().any(|effect| {
            matches!(effect, Effect::Host { request: HostRequest::Command(command), .. } if matches(command))
        }),
        _ => false,
    })
}

/// Starts a kernel on `surface` and connects its fresh host. Returns the kernel session.
fn started(notebook: &mut Notebook, surface: SurfaceId) -> KernelSessionId {
    let (info, plan) = notebook.start_kernel(surface, size(), None, at(1)).expect("started");
    assert!(effects(&plan).iter().any(|e| matches!(e, Effect::StartHost(id) if *id == info.id)));
    notebook.host_connected(info.id, &fresh(info.id), HOST, at(2));
    info.id
}

fn submit(notebook: &mut Notebook, document: DocumentId, text: &str) -> (RunId, Plan) {
    let request = Request::SubmitCommand(pb::SubmitCommand {
        document: document.to_bytes().to_vec(),
        text: text.into(),
    });
    let (answer, plan) = notebook.serve(&request, at(3)).expect("served").expect("submitted");
    let pb::server_message::Body::Run(run) = answer else {
        panic!("expected a run, got {answer:?}")
    };
    (RunId::from_bytes(&run.id).expect("a run ID"), plan)
}

#[test]
fn a_raw_kernel_is_one_run_that_ends_unknown_with_its_kernel() {
    let (mut notebook, surface, document) = notebook(KernelLevel::Raw);
    let (info, plan) = notebook.start_kernel(surface, size(), None, at(1)).unwrap();
    let kernel = info.id;
    // Stored before anything refers to it, then bound to its surface.
    let writes: Vec<&Write> = commits(&plan).into_iter().flat_map(|c| c.writes.iter()).collect();
    assert!(matches!(writes[0], Write::InsertKernel(record) if record.info.id == kernel));
    assert!(matches!(writes[1], Write::UpdateSurface(s, 1) if s.kernel == Some(kernel)));
    let run = notebook.live(kernel).raw_run().expect("the one run of a Raw kernel");
    assert_eq!(notebook.live(kernel).session().state(), KernelState::Starting, "until launched");
    let doc = notebook.document(document).unwrap();
    assert_eq!(doc.run(run).unwrap().submitted_text, "", "a Raw run is given no text");

    // A fresh host is launched with the run.
    let plan = notebook.host_connected(kernel, &fresh(kernel), HOST, at(2));
    assert!(
        matches!(&commands(&plan)[..], [HostCommand::Launch { raw_run: Some(r), .. }] if *r == run)
    );
    assert_eq!(notebook.live(kernel).session().state(), KernelState::Busy(run));

    // No other run is accepted (spec §4.2).
    let refused = notebook
        .serve(
            &Request::SubmitCommand(pb::SubmitCommand {
                document: document.to_bytes().to_vec(),
                text: "ls".into(),
            }),
            at(3),
        )
        .unwrap()
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::Busy);

    notebook.host_event(
        kernel,
        1,
        HostEvent::RunStarted { run, at: Timestamp(10), cwd: None, type_ahead_discarded: 0 },
        0,
        at(10),
    );
    let started = notebook.document(document).unwrap().run(run).unwrap().clone();
    assert_eq!(
        (started.status, started.execution_number, started.verified),
        (RunStatus::Running, Some(1), false)
    );

    let lines = vec![line("hello"), line("world")];
    let plan = notebook.host_event(
        kernel,
        2,
        HostEvent::Output {
            stream: OutputStream::Run(run),
            first_line: 0,
            lines,
            at: Timestamp(11),
        },
        100,
        at(11),
    );
    assert!(
        matches!(plan.steps(), [Step::Append { first_line: 0, lines, .. }] if lines.len() == 2)
    );
    assert!(durable(&plan).is_empty(), "lines are acknowledged after their flush");

    let plan = notebook.host_event(
        kernel,
        3,
        HostEvent::KernelExited { exit: KernelExit::Code(7), at: Timestamp(20) },
        0,
        at(20),
    );
    let commit = commits(&plan)[0];
    assert_eq!(commit.publish, Some(kernel), "the run's lines are published first");
    assert_eq!(commit.acked, Some((kernel, 3)));
    assert_eq!(
        commit.expect,
        vec![(
            OutputSource::Run(run),
            OutputSize { lines: 2, bytes: 10, longest_line_cells: 5, ..OutputSize::default() }
        )]
    );
    assert_eq!(durable(&plan), vec![(3, 100)], "acknowledged with the output's credit");
    let ended = notebook.document(document).unwrap().run(run).unwrap().clone();
    assert_eq!(ended.status, RunStatus::Unknown, "spec §3.4: Raw level has no exit status");
    assert_eq!(ended.output.lines, 2);
    assert_eq!(notebook.live(kernel).session().state(), KernelState::Ended(KernelExit::Code(7)));
    // The size delta comes before the delta that finishes the run.
    let changes: Vec<_> = deltas(&plan).iter().flat_map(|d| d.changes.iter()).collect();
    let grown = changes.iter().position(|c| matches!(c, console_domain::document::DocumentChange::RunUpdated(r) if r.status == RunStatus::Running && r.output.lines == 2));
    let finished = changes.iter().position(|c| matches!(c, console_domain::document::DocumentChange::RunUpdated(r) if r.status == RunStatus::Unknown));
    assert!(grown.unwrap() < finished.unwrap());
    assert_eq!(notebook.live_kernels(), 0);
}

#[test]
fn runs_queue_in_order_with_execution_numbers_and_submit_after_their_commit() {
    let (mut notebook, surface, document) = notebook(KernelLevel::Full);
    let kernel = started(&mut notebook, surface);
    assert_eq!(notebook.live(kernel).session().state(), KernelState::Starting);

    // Submitted while starting: queued until hello.
    let (first, plan) = submit(&mut notebook, document, "echo one");
    assert!(commands(&plan).is_empty(), "not before hello");
    let added = step_of(&plan, |w| matches!(w, Write::AddHistory(e) if e.run == first));
    assert!(added.is_some(), "every submitted command goes into the history (spec §3.3)");

    let plan = notebook.host_event(
        kernel,
        1,
        HostEvent::KernelHello { level: KernelLevel::Full, cwd: None, wsl: None },
        0,
        at(4),
    );
    assert_eq!(
        commands(&plan),
        vec![HostCommand::SubmitRun { run: first, text: "echo one".into() }]
    );
    let (second, plan) = submit(&mut notebook, document, "echo two");
    assert!(commands(&plan).is_empty(), "the kernel is busy: queued");
    assert_eq!(notebook.live(kernel).session().queued().collect::<Vec<_>>(), vec![second]);

    notebook.host_event(
        kernel,
        2,
        HostEvent::RunStarted { run: first, at: Timestamp(5), cwd: None, type_ahead_discarded: 0 },
        0,
        at(5),
    );
    let plan = notebook.host_event(
        kernel,
        3,
        HostEvent::RunFinished {
            run: first,
            at: Timestamp(6),
            status: RunStatus::Succeeded,
            cwd: None,
            interactive: false,
        },
        0,
        at(6),
    );
    // The next run is handed over after the commit that finished the first.
    let finished = step_of(&plan, |w| matches!(w, Write::Delta(_))).unwrap();
    let handed = effect_step_of(
        &plan,
        |c| matches!(c, HostCommand::SubmitRun { run, .. } if *run == second),
    )
    .unwrap();
    assert!(finished < handed);
    assert!(
        step_of(
            &plan,
            |w| matches!(w, Write::HistoryFinished(r, RunStatus::Succeeded, _) if *r == first)
        )
        .is_some()
    );

    notebook.host_event(
        kernel,
        4,
        HostEvent::RunStarted { run: second, at: Timestamp(7), cwd: None, type_ahead_discarded: 0 },
        0,
        at(7),
    );
    notebook.host_event(
        kernel,
        5,
        HostEvent::RunFinished {
            run: second,
            at: Timestamp(8),
            status: RunStatus::Failed(3),
            cwd: None,
            interactive: false,
        },
        0,
        at(8),
    );
    let doc = notebook.document(document).unwrap();
    let (a, b) = (doc.run(first).unwrap(), doc.run(second).unwrap());
    assert_eq!((a.execution_number, a.status, a.verified), (Some(1), RunStatus::Succeeded, true));
    assert_eq!((b.execution_number, b.status), (Some(2), RunStatus::Failed(3)));
    assert_eq!(notebook.live(kernel).session().state(), KernelState::Idle);
}

#[test]
fn a_queued_run_is_committed_before_its_submit_run() {
    let (mut notebook, surface, document) = notebook(KernelLevel::Full);
    let kernel = started(&mut notebook, surface);
    notebook.host_event(
        kernel,
        1,
        HostEvent::KernelHello { level: KernelLevel::Full, cwd: None, wsl: None },
        0,
        at(4),
    );
    let (run, plan) = submit(&mut notebook, document, "git status");
    let queued =
        step_of(&plan, |w| matches!(w, Write::Delta(_))).expect("the queued run is written");
    let handed =
        effect_step_of(&plan, |c| matches!(c, HostCommand::SubmitRun { run: r, .. } if *r == run))
            .expect("handed over");
    assert!(queued < handed, "C-2.0: commit a queued run before submit_run");
}

#[test]
fn startup_and_background_output_get_cells_of_their_own() {
    let (mut notebook, surface, document) = notebook(KernelLevel::Full);
    let kernel = started(&mut notebook, surface);
    let startup = HostEvent::Output {
        stream: OutputStream::Startup,
        first_line: 0,
        lines: vec![line("profile loaded")],
        at: Timestamp(3),
    };
    let plan = notebook.host_event(kernel, 1, startup, 50, at(3));
    // The cell is stored before the lines are handed to its writer.
    let created =
        plan.steps().iter().position(|s| matches!(s, Step::Commit(c) if !c.writes.is_empty()));
    let appended = plan.steps().iter().position(|s| matches!(s, Step::Append { .. }));
    assert!(created.unwrap() < appended.unwrap());
    let cell = notebook.document(document).unwrap().cells().last().unwrap().clone();
    assert!(matches!(cell.kind, CellKind::System(SystemNotice::StartupOutput(o)) if !o.sealed));

    // Hello ends the startup output: its lines are published, then the cell is sealed.
    let plan = notebook.host_event(
        kernel,
        2,
        HostEvent::KernelHello { level: KernelLevel::Full, cwd: None, wsl: None },
        0,
        at(4),
    );
    let commit = commits(&plan)[0];
    assert_eq!(commit.publish, Some(kernel));
    assert!(commit.close.contains(&OutputSource::Cell(cell.id)));
    let sealed = notebook.document(document).unwrap().cell(cell.id).unwrap().clone();
    assert!(
        matches!(sealed.kind, CellKind::System(SystemNotice::StartupOutput(o)) if o.sealed && o.output.lines == 1)
    );

    // Background output: one Output cell per burst, the earlier one sealed (spec §4.5 rule 2).
    let burst = |n: u64, first_line: u64| HostEvent::Output {
        stream: OutputStream::Background(n),
        first_line,
        lines: vec![line("done")],
        at: Timestamp(10 + n),
    };
    notebook.host_event(kernel, 3, burst(1, 0), 10, at(10));
    notebook.host_event(kernel, 4, burst(1, 1), 10, at(11));
    let plan = notebook.host_event(kernel, 5, burst(2, 0), 10, at(12));
    assert_eq!(durable(&plan), vec![(4, 20)], "the messages before the new burst are acknowledged");
    let outputs: Vec<_> = notebook
        .document(document)
        .unwrap()
        .cells()
        .iter()
        .filter_map(|c| match &c.kind {
            CellKind::Output(o) => Some(*o),
            _ => None,
        })
        .collect();
    assert_eq!(outputs.len(), 2);
    assert!(outputs[0].sealed && outputs[0].output.lines == 2);
    assert!(!outputs[1].sealed);
}

#[test]
fn unflushed_output_is_flushed_by_size_and_by_time() {
    let (mut notebook, surface, _document) = notebook(KernelLevel::Raw);
    let kernel = started(&mut notebook, surface);
    let run = notebook.live(kernel).raw_run().unwrap();
    let plan = notebook.host_event(
        kernel,
        1,
        HostEvent::RunStarted { run, at: Timestamp(3), cwd: None, type_ahead_discarded: 0 },
        0,
        at(3),
    );
    // Its acknowledgement is carried out, as the hub does once its commit is durable.
    assert_eq!(durable(&plan), vec![(1, 0)]);
    notebook.durable_carried_out(kernel);
    let output = |first_line: u64| HostEvent::Output {
        stream: OutputStream::Run(run),
        first_line,
        lines: vec![line("x")],
        at: Timestamp(4),
    };
    let start = at(4);
    let plan = notebook.host_event(kernel, 2, output(0), 1_000, start);
    assert!(durable(&plan).is_empty() && credits(&plan).is_empty(), "held in memory");
    assert_eq!(notebook.deadline(kernel), Some(start.mono + notebook.tunables().flush_interval));
    // Not yet due.
    assert!(notebook.tick(kernel, start).is_empty());
    let later = Now { mono: start.mono + Duration::from_secs(1), ..start };
    let plan = notebook.tick(kernel, later);
    // ADR-114: the lines are written first and their credit returns then; the acknowledgement
    // follows the commit.
    assert_eq!(step_kinds(&plan), ["write", "effects", "commit", "effects"]);
    assert_eq!((credits(&plan), durable(&plan)), (vec![1_000], vec![(2, 0)]));
    assert_eq!(notebook.deadline(kernel), None);
    // By size: at the flush threshold the lines go at once, unless the acknowledgement before
    // them is still on its way (its commit is queued on the store thread); then they are only
    // written, their credit returns, and they are published as soon as that acknowledgement
    // is carried out, with whatever arrived meanwhile.
    let big = notebook.tunables().flush_bytes;
    let plan = notebook.host_event(kernel, 3, output(1), big, at(5));
    assert!(durable(&plan).is_empty(), "the flush before is still on its way");
    assert_eq!(step_kinds(&plan), ["append", "write", "effects"]);
    assert_eq!(credits(&plan), vec![big], "written: out of memory, not durable");
    notebook.durable_carried_out(kernel);
    let due = notebook.deadline(kernel).expect("a flush is due");
    assert!(due <= at(5).mono, "due at once");
    let plan = notebook.tick(kernel, at(5));
    assert_eq!((credits(&plan), durable(&plan)), (vec![], vec![(3, 0)]), "acknowledged after");
    assert_eq!(step_kinds(&plan), ["commit", "effects"]);
    notebook.durable_carried_out(kernel);
    let plan = notebook.host_event(kernel, 4, output(2), big, at(6));
    assert_eq!(
        step_kinds(&plan),
        ["append", "write", "effects", "commit", "effects"],
        "with nothing on its way, at once"
    );
    assert_eq!((credits(&plan), durable(&plan)), (vec![big], vec![(4, 0)]));
    assert_eq!(commits(&plan)[0].acked, Some((kernel, 4)));
}

/// ADR-114: while acknowledgements wait for their commits, every flush size of output is
/// written and its credit returned, so the host goes on within its window; nothing is
/// acknowledged before the commit that holds it, and the next flush acknowledges everything
/// written meanwhile.
#[test]
fn credit_returns_when_lines_are_written_and_acknowledgements_wait_for_their_commit() {
    let (mut notebook, surface, _document) = notebook(KernelLevel::Raw);
    let kernel = started(&mut notebook, surface);
    let run = notebook.live(kernel).raw_run().unwrap();
    notebook.host_event(
        kernel,
        1,
        HostEvent::RunStarted { run, at: Timestamp(3), cwd: None, type_ahead_discarded: 0 },
        0,
        at(3),
    );
    // The acknowledgement of message 1 stays on its way: its commit is queued.
    let big = notebook.tunables().flush_bytes;
    let mut returned = 0;
    for seq in 2..10u64 {
        let plan = notebook.host_event(
            kernel,
            seq,
            HostEvent::Output {
                stream: OutputStream::Run(run),
                first_line: seq - 2,
                lines: vec![line("x")],
                at: Timestamp(4),
            },
            big / 2,
            at(4),
        );
        assert!(durable(&plan).is_empty(), "message {seq} is not durable yet");
        returned += credits(&plan).iter().sum::<u64>();
        assert!(seq < 3 || returned >= (seq - 2) * big / 2, "credit returned as written");
    }
    assert_eq!(returned, 8 * big / 2);
    notebook.durable_carried_out(kernel);
    let plan = notebook.tick(kernel, at(4));
    assert_eq!(durable(&plan), vec![(9, 0)], "one acknowledgement for everything written");
    let commit = commits(&plan)[0];
    assert_eq!((commit.publish, commit.acked), (Some(kernel), Some((kernel, 9))));
}

#[test]
fn a_kernel_that_exits_interrupts_its_run_and_withdraws_the_queue() {
    let (mut notebook, surface, document) = notebook(KernelLevel::Full);
    let kernel = started(&mut notebook, surface);
    notebook.host_event(
        kernel,
        1,
        HostEvent::KernelHello { level: KernelLevel::Full, cwd: None, wsl: None },
        0,
        at(4),
    );
    let (running, _) = submit(&mut notebook, document, "sleep 100");
    let (queued, _) = submit(&mut notebook, document, "echo never");
    notebook.host_event(
        kernel,
        2,
        HostEvent::RunStarted {
            run: running,
            at: Timestamp(5),
            cwd: None,
            type_ahead_discarded: 0,
        },
        0,
        at(5),
    );
    let plan = notebook.host_event(
        kernel,
        3,
        HostEvent::KernelExited { exit: KernelExit::Code(0), at: Timestamp(9) },
        0,
        at(9),
    );
    let doc = notebook.document(document).unwrap();
    assert_eq!(doc.run(running).unwrap().status, RunStatus::Interrupted, "spec §4.5 rule 3");
    assert!(doc.run(queued).is_none(), "spec §3.6: never re-executed, withdrawn");
    assert!(commands(&plan).is_empty(), "nothing is handed over to an ended kernel");
    assert!(
        step_of(
            &plan,
            |w| matches!(w, Write::HistoryFinished(r, RunStatus::Interrupted, _) if *r == queued)
        )
        .is_some()
    );
    assert!(matches!(
        notebook.live(kernel).session().state(),
        KernelState::Ended(KernelExit::Code(0))
    ));
}

#[test]
fn restart_ends_the_kernel_then_starts_a_new_session_numbered_from_one() {
    let (mut notebook, surface, document) = notebook(KernelLevel::Full);
    let old = started(&mut notebook, surface);
    notebook.host_event(
        old,
        1,
        HostEvent::KernelHello { level: KernelLevel::Full, cwd: None, wsl: None },
        0,
        at(4),
    );
    let (run, _) = submit(&mut notebook, document, "cd /tmp");
    let cwd = console_domain::env::EnvPath::Host("/tmp".into());
    notebook.host_event(
        old,
        2,
        HostEvent::RunStarted { run, at: Timestamp(5), cwd: None, type_ahead_discarded: 0 },
        0,
        at(5),
    );
    notebook.host_event(
        old,
        3,
        HostEvent::RunFinished {
            run,
            at: Timestamp(6),
            status: RunStatus::Succeeded,
            cwd: Some(cwd.clone()),
            interactive: false,
        },
        0,
        at(6),
    );

    let (info, plan) = notebook.restart_kernel(surface, size(), at(7)).unwrap();
    let new = info.id;
    assert_ne!(new, old, "a restarted kernel is a new kernel session (spec §2.4)");
    assert_eq!(info.launch.cwd, Some(cwd), "in the last working directory (spec §10.4)");
    assert_eq!(commands(&plan), vec![HostCommand::Terminate]);
    assert!(notebook.is_deferred(new));
    assert_eq!(
        notebook.start_kernel(surface, size(), None, at(7)).unwrap_err().code,
        ErrorCode::Busy
    );

    let plan = notebook.host_event(
        old,
        4,
        HostEvent::KernelExited { exit: KernelExit::Code(0), at: Timestamp(8) },
        0,
        at(8),
    );
    // The old record is final before the new one is stored (one live session per surface).
    let ended = step_of(
        &plan,
        |w| matches!(w, Write::UpdateKernel(r) if r.info.id == old && r.info.state.is_final()),
    );
    let inserted = step_of(&plan, |w| matches!(w, Write::InsertKernel(r) if r.info.id == new));
    assert!(ended.is_some() && inserted.is_some());
    let writes: Vec<&Write> = commits(&plan).into_iter().flat_map(|c| c.writes.iter()).collect();
    let ended_at = writes.iter().position(
        |w| matches!(w, Write::UpdateKernel(r) if r.info.id == old && r.info.state.is_final()),
    );
    let inserted_at =
        writes.iter().position(|w| matches!(w, Write::InsertKernel(r) if r.info.id == new));
    assert!(ended_at < inserted_at);
    assert!(effects(&plan).iter().any(|e| matches!(e, Effect::StartHost(id) if *id == new)));
    let doc = notebook.document(document).unwrap();
    assert!(doc.cells().iter().any(|c| matches!(c.kind, CellKind::System(SystemNotice::KernelRestarted { kernel_session }) if kernel_session == new)));

    notebook.host_connected(new, &fresh(new), HOST, at(9));
    notebook.host_event(
        new,
        1,
        HostEvent::KernelHello { level: KernelLevel::Full, cwd: None, wsl: None },
        0,
        at(9),
    );
    let (again, _) = submit(&mut notebook, document, "pwd");
    notebook.host_event(
        new,
        2,
        HostEvent::RunStarted { run: again, at: Timestamp(10), cwd: None, type_ahead_discarded: 0 },
        0,
        at(10),
    );
    assert_eq!(notebook.document(document).unwrap().run(again).unwrap().execution_number, Some(1));
}

#[test]
fn ending_a_kernel_escalates_after_each_step() {
    let (mut notebook, surface, _document) = notebook(KernelLevel::Full);
    let kernel = started(&mut notebook, surface);
    notebook.host_event(
        kernel,
        1,
        HostEvent::KernelHello { level: KernelLevel::Full, cwd: None, wsl: None },
        0,
        at(4),
    );
    let start = at(5);
    let plan = notebook.end_kernel(kernel, start).unwrap();
    assert_eq!(commands(&plan), vec![HostCommand::Terminate]);
    assert!(matches!(notebook.live(kernel).session().state(), KernelState::Ending(None)));
    let step = notebook.tunables().end_step;
    assert_eq!(notebook.deadline(kernel), Some(start.mono + step));
    let plan = notebook.tick(kernel, Now { mono: start.mono + step, ..start });
    assert_eq!(commands(&plan), vec![HostCommand::Kill]);
    let plan = notebook.tick(kernel, Now { mono: start.mono + step * 2, ..start });
    assert!(commands(&plan).is_empty());
    assert_eq!(notebook.live(kernel).session().state(), KernelState::Lost(LostReason::HostLost));
    // Ending an ended kernel changes nothing.
    assert!(notebook.end_kernel(kernel, start).unwrap().is_empty());
}

#[test]
fn interrupt_and_cancel_act_only_on_runs_in_the_right_state() {
    let (mut notebook, surface, document) = notebook(KernelLevel::Full);
    let kernel = started(&mut notebook, surface);
    notebook.host_event(
        kernel,
        1,
        HostEvent::KernelHello { level: KernelLevel::Full, cwd: None, wsl: None },
        0,
        at(4),
    );
    let (running, _) = submit(&mut notebook, document, "ping -t localhost");
    let (queued, _) = submit(&mut notebook, document, "echo later");
    let doc = document.to_bytes().to_vec();
    let interrupt = |run: RunId| {
        Request::InterruptRun(pb::InterruptRun {
            document: doc.clone(),
            run: run.to_bytes().to_vec(),
        })
    };
    let cancel = |run: RunId| {
        Request::CancelRun(pb::CancelRun { document: doc.clone(), run: run.to_bytes().to_vec() })
    };

    let (_, plan) = notebook.serve(&interrupt(running), at(5)).unwrap().unwrap();
    assert_eq!(commands(&plan), vec![HostCommand::Interrupt(running)]);
    // Behind the work queued before it (the run's own `submit_run` may wait for its commit).
    assert!(matches!(plan.steps().first(), Some(Step::Read(_))), "{:?}", plan.steps().len());
    assert!(commits(&plan).is_empty(), "an interrupt changes nothing");
    assert_eq!(
        notebook.serve(&interrupt(queued), at(5)).unwrap().unwrap_err().code,
        ErrorCode::Busy
    );
    assert_eq!(
        notebook.serve(&cancel(running), at(5)).unwrap().unwrap_err().code,
        ErrorCode::Busy,
        "handed over"
    );
    let (_, plan) = notebook.serve(&cancel(queued), at(5)).unwrap().unwrap();
    assert!(plan.needs_store());
    assert!(notebook.document(document).unwrap().run(queued).is_none());
    assert_eq!(notebook.live(kernel).session().queued().count(), 0);
}

#[test]
fn a_lost_host_interrupts_the_run_and_says_why_in_the_document() {
    let (mut notebook, surface, document) = notebook(KernelLevel::Full);
    let kernel = started(&mut notebook, surface);
    notebook.host_event(
        kernel,
        1,
        HostEvent::KernelHello { level: KernelLevel::Full, cwd: None, wsl: None },
        0,
        at(4),
    );
    let (run, _) = submit(&mut notebook, document, "cargo build");
    notebook.host_event(
        kernel,
        2,
        HostEvent::RunStarted { run, at: Timestamp(5), cwd: None, type_ahead_discarded: 0 },
        0,
        at(5),
    );
    notebook.host_failed(kernel, HostFailure::Lost, at(6));
    let doc = notebook.document(document).unwrap();
    assert_eq!(doc.run(run).unwrap().status, RunStatus::Interrupted);
    assert!(doc.cells().iter().any(|c| matches!(
        c.kind,
        CellKind::System(SystemNotice::SessionEnded { reason: LostReason::HostLost, .. })
    )));
    assert_eq!(notebook.live(kernel).session().state(), KernelState::Lost(LostReason::HostLost));
}

#[test]
fn a_host_that_never_starts_fails_the_session() {
    let (mut notebook, surface, document) = notebook(KernelLevel::Raw);
    let (info, _) = notebook.start_kernel(surface, size(), None, at(1)).unwrap();
    let run = notebook.live(info.id).raw_run().unwrap();
    notebook.host_failed(info.id, HostFailure::NotStarted, at(2));
    assert_eq!(
        notebook.live(info.id).session().state(),
        KernelState::Failed(FailureReason::HostUnavailable)
    );
    let ended = notebook.document(document).unwrap().run(run).unwrap().clone();
    assert_eq!((ended.status, ended.started_at), (RunStatus::Interrupted, None));
    // A later start is allowed and counts as a restart.
    let (again, plan) = notebook.start_kernel(surface, size(), None, at(3)).unwrap();
    assert_ne!(again.id, info.id);
    assert!(deltas(&plan).iter().any(|d| d.changes.iter().any(|c| matches!(c, console_domain::document::DocumentChange::CellInserted { cell, .. } if matches!(cell.kind, CellKind::System(SystemNotice::KernelRestarted { .. }))))));
}

#[test]
fn after_a_reconnect_runs_wait_until_the_resent_messages_are_handled() {
    let (mut notebook, surface, document) = notebook(KernelLevel::Full);
    let kernel = started(&mut notebook, surface);
    notebook.host_event(
        kernel,
        1,
        HostEvent::KernelHello { level: KernelLevel::Full, cwd: None, wsl: None },
        0,
        at(4),
    );
    let (first, _) = submit(&mut notebook, document, "one");
    let (second, _) = submit(&mut notebook, document, "two");
    notebook.host_disconnected(kernel, at(5));
    // The host had started and finished the first run meanwhile: it resends seq 2 and 3.
    let status = HostStatus { launched: true, next_seq: 4, run: None, ..fresh(kernel) };
    let plan = notebook.host_connected(kernel, &status, HOST, at(6));
    assert!(commands(&plan).is_empty(), "no run before the resent messages are handled");
    notebook.host_event(
        kernel,
        2,
        HostEvent::RunStarted { run: first, at: Timestamp(7), cwd: None, type_ahead_discarded: 0 },
        0,
        at(7),
    );
    let plan = notebook.host_event(
        kernel,
        3,
        HostEvent::RunFinished {
            run: first,
            at: Timestamp(8),
            status: RunStatus::Succeeded,
            cwd: None,
            interactive: false,
        },
        0,
        at(8),
    );
    assert_eq!(commands(&plan), vec![HostCommand::SubmitRun { run: second, text: "two".into() }]);
}

#[test]
fn deleting_an_output_cell_that_takes_lines_is_refused() {
    let (mut notebook, surface, document) = notebook(KernelLevel::Full);
    let kernel = started(&mut notebook, surface);
    notebook.host_event(
        kernel,
        1,
        HostEvent::Output {
            stream: OutputStream::Startup,
            first_line: 0,
            lines: vec![line("x")],
            at: Timestamp(3),
        },
        1,
        at(3),
    );
    let cell = notebook.document(document).unwrap().cells()[0].clone();
    let delete = Request::DeleteCell(pb::DeleteCell {
        document: document.to_bytes().to_vec(),
        cell: cell.id.to_bytes().to_vec(),
        expected_revision: cell.revision,
    });
    assert_eq!(notebook.serve(&delete, at(4)).unwrap().unwrap_err().code, ErrorCode::Busy);
}

#[test]
fn the_first_run_creates_a_workspace_and_starts_the_default_profile() {
    use console_platform::profiles::{DetectedProfile, Detection, ProfileSource, ShellFamily};
    let detected = |id: &str, family, program: &str| DetectedProfile {
        id: id.into(),
        name: id.into(),
        family,
        source: ProfileSource::HostShell,
        launch: console_domain::LaunchSpec {
            env: ExecEnv::Host,
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            env_overrides: Vec::new(),
        },
        version: None,
        hidden: false,
        note: None,
    };
    let detection = Detection {
        profiles: vec![
            detected("host:pwsh", ShellFamily::Pwsh, "/opt/pwsh"),
            detected("host:sh", ShellFamily::Other, "/bin/sh"),
            DetectedProfile {
                source: ProfileSource::Wsl,
                launch: console_domain::LaunchSpec {
                    env: ExecEnv::Wsl { distro: "Ubuntu".into() },
                    program: String::new(),
                    ..detected("x", ShellFamily::Other, "").launch
                },
                ..detected("wsl:Ubuntu", ShellFamily::Other, "")
            },
        ],
        default_id: Some("host:pwsh".into()),
        warnings: Vec::new(),
    };
    let mut notebook = Notebook::new(Tunables::default());
    assert!(notebook.needs_first_run());
    let plan = notebook.first_run(&detection, at(1));
    assert!(!notebook.needs_first_run());
    assert_eq!(notebook.profiles().count(), 3, "a WSL2 distribution is a profile (spec §6.10)");
    let levels: Vec<_> = notebook.profiles().map(|p| (p.name.clone(), p.launch.level)).collect();
    assert!(levels.contains(&("host:pwsh".into(), KernelLevel::Full)));
    assert!(levels.contains(&("host:sh".into(), KernelLevel::Raw)));
    assert!(levels.contains(&("wsl:Ubuntu".into(), KernelLevel::Full)), "{levels:?}");
    let workspace = notebook.workspaces().next().unwrap().clone();
    let views = notebook.views_of(workspace.id);
    assert_eq!(views.len(), 1);
    let surface = notebook.surfaces().next().unwrap().clone();
    assert_eq!(views[0].panes()[0].surface, surface.id);
    assert_eq!(notebook.profiles.get(&surface.profile).unwrap().name, "host:pwsh");
    let kernel = surface.kernel.expect("the kernel started");
    assert!(effects(&plan).iter().any(|e| matches!(e, Effect::StartHost(id) if *id == kernel)));
    assert_eq!(notebook.workspace_of(surface.id), Some(workspace.id));
    // Profiles before the surface, the surface before the view that shows it.
    let writes: Vec<&Write> = commits(&plan).into_iter().flat_map(|c| c.writes.iter()).collect();
    let profile_at = writes.iter().position(|w| matches!(w, Write::Profile(_))).unwrap();
    let surface_at = writes.iter().position(|w| matches!(w, Write::InsertSurface(_))).unwrap();
    let view_at = writes.iter().position(|w| matches!(w, Write::InsertView(_))).unwrap();
    assert!(profile_at < surface_at && surface_at < view_at);
    // The default profile is kept (spec §10.6), after the profile it names.
    assert_eq!(notebook.default_profile(), Some(surface.profile));
    let default_at = writes.iter().position(|w| matches!(w, Write::DefaultProfile(Some(_))));
    assert!(default_at.is_some_and(|at| at > profile_at), "{default_at:?}");
    // Each profile keeps the ID its detection gave it, by which detection finds it again.
    let ids = |id: &str| {
        writes.iter().any(|w| matches!(w, Write::ProfileDetected(_, detected) if detected == id))
    };
    assert!(ids("host:pwsh") && ids("host:sh"));
    assert_eq!(notebook.detected.get(&surface.profile).map(String::as_str), Some("host:pwsh"));
    // A second call does nothing.
    assert!(notebook.first_run(&detection, at(2)).is_empty());
}

#[test]
fn a_kernel_ended_before_its_launch_ends_without_one() {
    let (mut notebook, surface, document) = notebook(KernelLevel::Raw);
    let (info, _) = notebook.start_kernel(surface, size(), None, at(1)).unwrap();
    let run = notebook.live(info.id).raw_run().unwrap();
    // The end request comes while the host task still connects: nothing to send yet.
    let plan = notebook.end_kernel(info.id, at(2)).unwrap();
    assert!(commands(&plan).is_empty());
    assert!(matches!(notebook.live(info.id).session().state(), KernelState::Ending(None)));
    // The host connects: it gets the end of its session instead of a launch.
    let plan = notebook.host_connected(info.id, &fresh(info.id), HOST, at(3));
    assert_eq!(commands(&plan), vec![HostCommand::Terminate]);
    assert_eq!(notebook.live(info.id).session().state(), KernelState::Ended(KernelExit::Unknown));
    let ended = notebook.document(document).unwrap().run(run).unwrap().clone();
    assert_eq!((ended.status, ended.started_at), (RunStatus::Interrupted, None));
    assert_eq!(notebook.live_kernels(), 0);
}

/// Spec §10.4: a kernel session the store records as live whose host is gone at the daemon's
/// start is lost: its run ends Interrupted, its queue is withdrawn, its surface says why.
#[test]
fn a_live_session_without_its_host_at_start_is_lost() {
    let (mut notebook, surface, document) = notebook(KernelLevel::Full);
    let kernel = started(&mut notebook, surface);
    notebook.host_event(
        kernel,
        1,
        HostEvent::KernelHello { level: KernelLevel::Full, cwd: None, wsl: None },
        0,
        at(4),
    );
    let (running, _) = submit(&mut notebook, document, "sleep 100");
    let (queued, _) = submit(&mut notebook, document, "echo never");
    notebook.host_event(
        kernel,
        2,
        HostEvent::RunStarted {
            run: running,
            at: Timestamp(5),
            cwd: None,
            type_ahead_discarded: 0,
        },
        0,
        at(5),
    );
    // What a restarted daemon loads: the record as stored, without the state machine.
    let record = notebook.live(kernel).record();
    notebook.kernels.remove(&kernel);
    let plan = notebook.lost_at_start(record, None, at(9));
    let doc = notebook.document(document).unwrap();
    assert_eq!(doc.run(running).unwrap().status, RunStatus::Interrupted);
    assert!(doc.run(queued).is_none());
    assert!(doc.cells().iter().any(|c| matches!(c.kind, CellKind::System(SystemNotice::SessionEnded { kernel_session, .. }) if kernel_session == kernel)));
    let final_record = commits(&plan)
        .into_iter()
        .flat_map(|c| c.writes.iter())
        .find_map(|w| match w {
            Write::UpdateKernel(r) if r.info.id == kernel => Some(r.clone()),
            _ => None,
        })
        .expect("the record is written");
    assert_eq!(final_record.info.state, KernelState::Lost(LostReason::HostLost));
    assert!(final_record.ended_at.is_some());
    assert_eq!(notebook.live_kernels(), 0);
}

/// The serving layer's seam (`crate::seam`): every applied delta is taken once, in order, and
/// the document is at the sequence number of the last one taken.
#[test]
fn changes_are_taken_in_order_and_the_document_is_at_the_last_one() {
    let (mut notebook, surface, document) = notebook(KernelLevel::Full);
    let kernel = started(&mut notebook, surface);
    notebook.host_event(
        kernel,
        1,
        HostEvent::KernelHello { level: KernelLevel::Full, cwd: None, wsl: None },
        0,
        at(4),
    );
    submit(&mut notebook, document, "one");
    submit(&mut notebook, document, "two");
    let changes = notebook.take_changes();
    let seqs: Vec<u64> =
        changes.deltas.iter().filter(|d| d.document == document).map(|d| d.seq).collect();
    assert_eq!(seqs, (1..=seqs.len() as u64).collect::<Vec<_>>(), "consecutive, from 1");
    assert_eq!(seqs.last().copied(), Some(notebook.document(document).unwrap().seq()));
    assert!(
        changes.kernels.iter().any(|info| info.id == kernel && info.state == KernelState::Idle)
    );
    assert!(notebook.take_changes().is_empty(), "each change is taken once");
}

fn hello(notebook: &mut Notebook, kernel: KernelSessionId) {
    notebook.host_event(
        kernel,
        1,
        HostEvent::KernelHello { level: KernelLevel::Full, cwd: None, wsl: None },
        0,
        at(4),
    );
}

/// Review M1-04 round 1: a `submit_run` lost with a broken connection (the host task drops
/// the requests of a broken connection) is handed over again when the host's status shows it
/// does not hold the run; a host that holds it gets nothing (it would ignore a repetition).
#[test]
fn a_run_handed_over_before_a_broken_connection_is_handed_over_again() {
    let (mut notebook, surface, document) = notebook(KernelLevel::Full);
    let kernel = started(&mut notebook, surface);
    hello(&mut notebook, kernel);
    let (run, plan) = submit(&mut notebook, document, "cargo test");
    let submit_run = HostCommand::SubmitRun { run, text: "cargo test".into() };
    assert_eq!(commands(&plan), vec![submit_run.clone()]);
    assert_eq!(notebook.live(kernel).session().state(), KernelState::Busy(run));

    // The connection broke before the host read it: nothing to resend, no run held.
    notebook.host_disconnected(kernel, at(5));
    let lost = HostStatus { launched: true, next_seq: 2, run: None, ..fresh(kernel) };
    let plan = notebook.host_connected(kernel, &lost, HOST, at(6));
    assert_eq!(commands(&plan), vec![submit_run.clone()]);

    // It broke again after the host took it: the host holds the run, nothing is sent.
    notebook.host_disconnected(kernel, at(7));
    let held = HostStatus { launched: true, next_seq: 2, run: Some(run), ..fresh(kernel) };
    assert!(commands(&notebook.host_connected(kernel, &held, HOST, at(8))).is_empty());

    // The host started it and resends that first: once handled, nothing is handed over.
    notebook.host_disconnected(kernel, at(9));
    let resent = HostStatus { launched: true, next_seq: 3, run: None, ..fresh(kernel) };
    assert!(commands(&notebook.host_connected(kernel, &resent, HOST, at(10))).is_empty());
    let plan = notebook.host_event(
        kernel,
        2,
        HostEvent::RunStarted { run, at: Timestamp(11), cwd: None, type_ahead_discarded: 0 },
        0,
        at(11),
    );
    assert!(commands(&plan).is_empty(), "a started run is never handed over again");
}

/// Review M1-04 round 1: a session the store records as live whose host was not reconnected
/// after the daemon's start is refused with `BUSY` until it can be reconnected; nothing is
/// answered as done that was not done.
#[test]
fn a_session_not_reconnected_since_the_start_is_neither_ended_nor_restarted() {
    let (mut notebook, surface, _document) = notebook(KernelLevel::Full);
    let kernel = started(&mut notebook, surface);
    hello(&mut notebook, kernel);
    let record = notebook.live(kernel).record();
    notebook.kernels.remove(&kernel);
    notebook.keep_stored(record);

    assert_eq!(notebook.end_kernel(kernel, at(5)).unwrap_err().code, ErrorCode::Busy);
    let restart = notebook.restart_kernel(surface, size(), at(5));
    assert_eq!(restart.map(|_| ()).unwrap_err().code, ErrorCode::Busy);
    assert_eq!(notebook.kernels.len(), 1, "no successor was made");
    assert_eq!(notebook.live_kernels(), 1);
}

/// Review M1-04 round 1: the end of a kernel is committed before the host is told to end it.
#[test]
fn an_end_is_recorded_before_the_host_is_told() {
    let (mut notebook, surface, _document) = notebook(KernelLevel::Full);
    let kernel = started(&mut notebook, surface);
    hello(&mut notebook, kernel);
    let plan = notebook.end_kernel(kernel, at(5)).unwrap();
    let recorded = step_of(&plan, |w| {
        matches!(w, Write::UpdateKernel(r) if r.info.id == kernel
            && matches!(r.info.state, KernelState::Ending(_)))
    })
    .expect("the end is recorded");
    let told = effect_step_of(&plan, |c| *c == HostCommand::Terminate).expect("told");
    assert!(recorded < told, "commit {recorded}, terminate {told}");
}

/// Spec §10.4: a live session whose host is gone at the start ended with the system when the
/// system booted after the session started, and with the engine otherwise.
#[test]
fn a_session_lost_at_start_says_whether_the_system_restarted() {
    for (boot, reason) in [
        (Some(Timestamp(50)), LostReason::SystemRestart),
        (Some(Timestamp(0)), LostReason::EngineStopped),
        (None, LostReason::HostLost),
    ] {
        let (mut notebook, surface, document) = notebook(KernelLevel::Full);
        let kernel = started(&mut notebook, surface);
        hello(&mut notebook, kernel);
        let record = notebook.live(kernel).record();
        assert_eq!(record.started_at, Timestamp(1));
        notebook.kernels.remove(&kernel);
        notebook.lost_at_start(record, boot, at(90));
        let doc = notebook.document(document).unwrap();
        assert!(
            doc.cells().iter().any(|c| matches!(
                c.kind,
                CellKind::System(SystemNotice::SessionEnded { reason: r, .. }) if r == reason
            )),
            "{boot:?}: {reason:?}"
        );
    }
}

/// M1-02: a run handed over that never started (the kernel exited first) ends Interrupted
/// without a `run_started`; the queue behind it is withdrawn.
#[test]
fn a_handed_over_run_that_never_started_ends_interrupted_with_its_kernel() {
    let (mut notebook, surface, document) = notebook(KernelLevel::Full);
    let kernel = started(&mut notebook, surface);
    hello(&mut notebook, kernel);
    let (handed, plan) = submit(&mut notebook, document, "cargo test");
    assert_eq!(commands(&plan).len(), 1, "handed over");
    let (queued, _) = submit(&mut notebook, document, "echo later");
    notebook.host_event(
        kernel,
        2,
        HostEvent::KernelExited { exit: KernelExit::Code(1), at: Timestamp(6) },
        0,
        at(6),
    );
    let doc = notebook.document(document).unwrap();
    let run = doc.run(handed).unwrap();
    assert_eq!((run.status, run.started_at), (RunStatus::Interrupted, None));
    assert!(doc.run(queued).is_none(), "never started: withdrawn");
    assert_eq!(notebook.live(kernel).session().state(), KernelState::Ended(KernelExit::Code(1)));
}

/// Contract C-2.2 (host.md "Keys (1.2)"): a host below 1.2 cannot decode a modifier or media
/// key, so the daemon sends it none; every other event goes to any host.
#[test]
fn keys_of_1_2_go_only_to_a_host_of_1_2() {
    use console_domain::input::{InputEvent, Key, KeyAction, KeyEvent, Modifiers, NamedKey};
    let key = |named| {
        InputEvent::Key(KeyEvent {
            key: Key::Named(named),
            action: KeyAction::Press,
            modifiers: Modifiers::empty(),
            text: String::new(),
            physical: None,
            shifted: None,
            windows_vk: None,
        })
    };
    let (shift, escape) = (key(NamedKey::ShiftLeft), key(NamedKey::Escape));
    let (mut notebook, surface, _) = notebook(KernelLevel::Full);
    let (info, _) = notebook.start_kernel(surface, size(), None, at(1)).unwrap();
    assert!(!notebook.live(info.id).host_takes(&escape), "no host connected yet");
    notebook.host_connected(info.id, &fresh(info.id), console_protocol::host::V1_1, at(2));
    assert!(notebook.live(info.id).host_takes(&escape));
    assert!(!notebook.live(info.id).host_takes(&shift), "a 1.1 host cannot decode it");
    notebook.host_disconnected(info.id, at(3));
    notebook.host_connected(info.id, &fresh(info.id), console_protocol::host::V1_2, at(4));
    assert!(notebook.live(info.id).host_takes(&shift));
}

/// Spec §4.2, host protocol 1.1: a Full kernel's launch names its fallback run, recorded with
/// the session before. When its integration does not come up the host says `kernel_hello` RAW
/// and starts that run itself: the runs queued meanwhile end Interrupted without starting, the
/// fallback run gets a command cell without text, and nothing is handed over. The run ends
/// with the session. A 1.0 host is never told of a fallback run.
#[test]
fn a_kernel_that_falls_back_to_raw_is_its_fallback_run() {
    let (mut notebook, surface, document) = notebook(KernelLevel::Full);
    let (info, plan) = notebook.start_kernel(surface, size(), None, at(1)).unwrap();
    let kernel = info.id;
    let fallback = notebook.live(kernel).session().fallback_run().expect("a fallback run");
    let inserted = commits(&plan)
        .iter()
        .flat_map(|c| c.writes.iter())
        .any(|w| matches!(w, Write::InsertKernel(r) if r.info.fallback_run == Some(fallback)));
    assert!(inserted, "recorded with the session");
    let old = notebook.host_connected(kernel, &fresh(kernel), console_protocol::host::V1_0, at(2));
    assert!(matches!(&commands(&old)[..], [HostCommand::Launch { raw_run: None, .. }]), "1.0");
    notebook.host_disconnected(kernel, at(2));
    let plan = notebook.host_connected(kernel, &fresh(kernel), HOST, at(2));
    assert!(
        matches!(&commands(&plan)[..], [HostCommand::Launch { raw_run: Some(r), .. }] if *r == fallback),
        "1.1"
    );

    let (queued, _) = submit(&mut notebook, document, "echo early");
    let plan = notebook.host_event(
        kernel,
        1,
        HostEvent::KernelHello { level: KernelLevel::Raw, cwd: None, wsl: None },
        0,
        at(20),
    );
    assert!(commands(&plan).is_empty(), "nothing is handed over");
    assert_eq!(notebook.live(kernel).raw_run(), Some(fallback));
    assert_eq!(notebook.live(kernel).session().state(), KernelState::Busy(fallback));
    let doc = notebook.document(document).unwrap();
    let early = doc.run(queued).expect("kept");
    assert_eq!((early.status, early.started_at), (RunStatus::Interrupted, None));
    assert_eq!(doc.run(fallback).unwrap().submitted_text, "");

    notebook.host_event(
        kernel,
        2,
        HostEvent::RunStarted {
            run: fallback,
            at: Timestamp(21),
            cwd: None,
            type_ahead_discarded: 0,
        },
        0,
        at(21),
    );
    // A lost connection: the host holds its run, nothing is handed over again.
    notebook.host_disconnected(kernel, at(22));
    let status = HostStatus { launched: true, next_seq: 3, run: Some(fallback), ..fresh(kernel) };
    assert!(commands(&notebook.host_connected(kernel, &status, HOST, at(23))).is_empty());
    notebook.host_event(
        kernel,
        3,
        HostEvent::KernelExited { exit: KernelExit::Code(0), at: Timestamp(30) },
        0,
        at(30),
    );
    let ended = notebook.document(document).unwrap().run(fallback).unwrap().clone();
    assert_eq!(ended.status, RunStatus::Unknown, "it ends with the session");
}

/// A session that fell back to Raw is restored with its fallback run as its one run.
#[test]
fn a_session_that_fell_back_is_restored_with_its_fallback_run() {
    let (mut notebook, surface, _document) = notebook(KernelLevel::Full);
    let kernel = started(&mut notebook, surface);
    let fallback = notebook.live(kernel).session().fallback_run().unwrap();
    notebook.host_event(
        kernel,
        1,
        HostEvent::KernelHello { level: KernelLevel::Raw, cwd: None, wsl: None },
        0,
        at(20),
    );
    notebook.host_event(
        kernel,
        2,
        HostEvent::RunStarted {
            run: fallback,
            at: Timestamp(21),
            cwd: None,
            type_ahead_discarded: 0,
        },
        0,
        at(21),
    );
    let record = notebook.live(kernel).record();
    assert_eq!(record.info.fallback_run, Some(fallback));
    notebook.kernels.remove(&kernel);
    notebook
        .restore_kernel(&record, 2, |_| Ok(StreamSize::default()), |_| Ok(None))
        .expect("restored");
    assert_eq!(notebook.live(kernel).raw_run(), Some(fallback));
    let status = HostStatus { launched: true, next_seq: 3, run: Some(fallback), ..fresh(kernel) };
    assert!(commands(&notebook.host_connected(kernel, &status, HOST, at(23))).is_empty());
}

/// Spec §10.4: a live session restored from the store after a daemon restart resumes where
/// the store is: its run in progress, its queue, the last host message stored, and its run's
/// stream at the stored size; the reconnected host's resent messages finish the run and the
/// next run is handed over.
#[test]
fn a_session_restored_from_the_store_resumes_where_the_store_is() {
    let (mut notebook, surface, document) = notebook(KernelLevel::Full);
    let kernel = started(&mut notebook, surface);
    hello(&mut notebook, kernel);
    let (one, _) = submit(&mut notebook, document, "one");
    let (two, _) = submit(&mut notebook, document, "two");
    notebook.host_event(
        kernel,
        2,
        HostEvent::RunStarted { run: one, at: Timestamp(5), cwd: None, type_ahead_discarded: 0 },
        0,
        at(5),
    );
    // What a restarted daemon loads: the record, and three lines of the run stored.
    let record = notebook.live(kernel).record();
    notebook.kernels.remove(&kernel);
    let lines: Vec<LogicalLine> = (0..3).map(|n| line(&format!("line {n}"))).collect();
    let mut stored = StreamSize::default();
    stored.append(0, &lines).unwrap();
    notebook
        .restore_kernel(
            &record,
            2,
            |source| match source {
                OutputSource::Run(run) if run == one => Ok(stored),
                other => Err(format!("no stream {other:?}")),
            },
            |_| Ok(None),
        )
        .expect("restored");
    let restored = notebook.live(kernel);
    assert_eq!(restored.session().state(), KernelState::Busy(one));
    assert_eq!(restored.session().queued().collect::<Vec<_>>(), vec![two]);
    assert_eq!(notebook.stored_seq(kernel), 2);

    // The host holds the run and resends one message: nothing is handed over meanwhile.
    let status = HostStatus { launched: true, next_seq: 4, run: Some(one), ..fresh(kernel) };
    assert!(commands(&notebook.host_connected(kernel, &status, HOST, at(10))).is_empty());
    let resent: Vec<LogicalLine> = (0..4).map(|n| line(&format!("line {n}"))).collect();
    let plan = notebook.host_event(
        kernel,
        3,
        HostEvent::Output {
            stream: OutputStream::Run(one),
            first_line: 0,
            lines: resent,
            at: Timestamp(11),
        },
        0,
        at(11),
    );
    assert!(commands(&plan).is_empty(), "still catching up");
    let plan = notebook.host_event(
        kernel,
        4,
        HostEvent::RunFinished {
            run: one,
            at: Timestamp(12),
            status: RunStatus::Succeeded,
            cwd: None,
            interactive: false,
        },
        0,
        at(12),
    );
    assert_eq!(commands(&plan), vec![HostCommand::SubmitRun { run: two, text: "two".into() }]);
}

/// A record that does not agree with itself is not restored (the caller keeps it as recorded).
#[test]
fn a_record_that_does_not_agree_is_not_restored() {
    let (mut notebook, surface, _document) = notebook(KernelLevel::Full);
    let kernel = started(&mut notebook, surface);
    hello(&mut notebook, kernel);
    let mut record = notebook.live(kernel).record();
    notebook.kernels.remove(&kernel);
    // Fell back to Raw without a fallback run.
    record.info.level = KernelLevel::Raw;
    assert!(
        notebook.restore_kernel(&record, 1, |_| Ok(StreamSize::default()), |_| Ok(None)).is_err()
    );
    assert!(notebook.kernel(kernel).is_none());
}

/// A Raw kernel restored with its one run started resumes without handing anything over.
#[test]
fn a_raw_session_restored_from_the_store_hands_nothing_over() {
    let (mut notebook, surface, document) = notebook(KernelLevel::Raw);
    let (info, _) = notebook.start_kernel(surface, size(), None, at(1)).unwrap();
    notebook.host_connected(info.id, &fresh(info.id), HOST, at(2));
    let run = notebook.live(info.id).raw_run().unwrap();
    notebook.host_event(
        info.id,
        1,
        HostEvent::RunStarted { run, at: Timestamp(3), cwd: None, type_ahead_discarded: 0 },
        0,
        at(3),
    );
    let record = notebook.live(info.id).record();
    notebook.kernels.remove(&info.id);
    notebook
        .restore_kernel(&record, 1, |_| Ok(StreamSize::default()), |_| Ok(None))
        .expect("restored");
    assert_eq!(notebook.live(info.id).raw_run(), Some(run));
    assert_eq!(notebook.live(info.id).session().state(), KernelState::Busy(run));
    let status = HostStatus { launched: true, next_seq: 2, run: Some(run), ..fresh(info.id) };
    assert!(commands(&notebook.host_connected(info.id, &status, HOST, at(4))).is_empty());
    assert!(notebook.document(document).unwrap().run(run).unwrap().started_at.is_some());
}

/// Spec §10.4: the store does not record that a run was handed over (only that it started).
/// A daemon killed in between restores the run as queued; the host, which holds it, resends
/// its start, and the run executes with its lines kept.
#[test]
fn a_run_handed_over_by_the_daemon_before_starts_when_its_host_says_so() {
    for level in [KernelLevel::Raw, KernelLevel::Full] {
        let (mut notebook, surface, document) = notebook(level);
        let (info, _) = notebook.start_kernel(surface, size(), None, at(1)).unwrap();
        let kernel = info.id;
        // What the store holds: the session as it was stored, before any host message.
        let run = if level == KernelLevel::Raw {
            notebook.live(kernel).raw_run().unwrap()
        } else {
            notebook.host_connected(kernel, &fresh(kernel), HOST, at(2));
            hello(&mut notebook, kernel);
            let (run, plan) = submit(&mut notebook, document, "one");
            assert_eq!(commands(&plan).len(), 1, "handed over");
            run
        };
        let mut record = notebook.live(kernel).record();
        let seq = notebook.stored_seq(kernel);
        if level == KernelLevel::Full {
            // The hand-over is not recorded: the record says Idle.
            record.info.state = KernelState::Idle;
        }
        notebook.kernels.remove(&kernel);
        notebook
            .restore_kernel(&record, seq, |_| Ok(StreamSize::default()), |_| Ok(None))
            .expect("restored");

        let status =
            HostStatus { launched: true, next_seq: seq + 3, run: Some(run), ..fresh(kernel) };
        assert!(commands(&notebook.host_connected(kernel, &status, HOST, at(10))).is_empty());
        notebook.host_event(
            kernel,
            seq + 1,
            HostEvent::RunStarted { run, at: Timestamp(11), cwd: None, type_ahead_discarded: 0 },
            0,
            at(11),
        );
        assert_eq!(notebook.live(kernel).session().state(), KernelState::Busy(run), "{level:?}");
        let plan = notebook.host_event(
            kernel,
            seq + 2,
            HostEvent::Output {
                stream: OutputStream::Run(run),
                first_line: 0,
                lines: vec![line("kept")],
                at: Timestamp(12),
            },
            0,
            at(12),
        );
        assert!(
            plan.steps().iter().any(|s| matches!(s, Step::Append { .. })),
            "{level:?}: the run takes its lines"
        );
        let doc = notebook.document(document).unwrap();
        assert!(doc.run(run).unwrap().started_at.is_some());
    }
}

/// A Full session restored with the hand-over of its first queued run unknown: the record says
/// Idle with `[a, b]` queued, while the daemon before had handed `a` over.
fn restored_idle() -> (Notebook, KernelSessionId, DocumentId, RunId, RunId) {
    let (mut notebook, surface, document) = notebook(KernelLevel::Full);
    let kernel = started(&mut notebook, surface);
    hello(&mut notebook, kernel);
    let (a, _) = submit(&mut notebook, document, "a");
    let (b, _) = submit(&mut notebook, document, "b");
    let mut record = notebook.live(kernel).record();
    record.info.state = KernelState::Idle;
    notebook.kernels.remove(&kernel);
    notebook
        .restore_kernel(&record, 1, |_| Ok(StreamSize::default()), |_| Ok(None))
        .expect("restored");
    (notebook, kernel, document, a, b)
}

fn cancel(document: DocumentId, run: RunId) -> Request {
    Request::CancelRun(pb::CancelRun {
        document: document.to_bytes().to_vec(),
        run: run.to_bytes().to_vec(),
    })
}

/// Review M1-04 rounds 2 and 3: until the host has connected, any queued run of a restored
/// session may have been handed over, so none is withdrawn.
#[test]
fn no_queued_run_of_a_restored_session_is_withdrawn_before_its_host_connects() {
    let (mut notebook, _kernel, document, a, b) = restored_idle();
    for run in [a, b] {
        let refused = notebook.serve(&cancel(document, run), at(5)).unwrap().unwrap_err();
        assert_eq!(refused.code, ErrorCode::Busy);
        assert!(notebook.document(document).unwrap().run(run).is_some());
    }
}

/// Review M1-04 round 2: the host says which run it holds, and that one executes, whatever the
/// order of the restored queue; nothing is handed over again.
#[test]
fn the_run_the_host_holds_executes_whatever_the_restored_order() {
    let (mut notebook, kernel, document, a, b) = restored_idle();
    let status = HostStatus { launched: true, next_seq: 2, run: Some(b), ..fresh(kernel) };
    let plan = notebook.host_connected(kernel, &status, HOST, at(6));
    assert!(commands(&plan).is_empty(), "the host holds it");
    assert_eq!(notebook.live(kernel).session().state(), KernelState::Busy(b));
    assert_eq!(notebook.live(kernel).session().queued().collect::<Vec<_>>(), vec![a]);
    // Now the host is known: the queued run may be withdrawn.
    notebook.serve(&cancel(document, a), at(7)).unwrap().expect("withdrawn");
}

/// Review M1-04 round 2 (spec §4.5 rule 3): a restored session lost before its host connected
/// ends its first queued run Interrupted (it may have run), and withdraws the others.
#[test]
fn a_restored_session_lost_before_its_host_connected_interrupts_its_first_queued_run() {
    let (mut notebook, kernel, document, a, b) = restored_idle();
    notebook.host_failed(kernel, HostFailure::Lost, at(8));
    let doc = notebook.document(document).unwrap();
    let first = doc.run(a).expect("kept");
    assert_eq!((first.status, first.started_at), (RunStatus::Interrupted, None));
    assert!(doc.run(b).is_none(), "withdrawn");
}

/// A restored session waits while its registration cannot be read. It is not restarted, but
/// it can be ended: the end is recorded at once, and the host is told when it is found, as for
/// a host that is reconnecting.
#[test]
fn a_session_waiting_for_its_host_can_be_ended_but_not_restarted() {
    let (mut notebook, kernel, _document, _a, _b) = restored_idle();
    let surface = notebook.live(kernel).session().surface();
    notebook.await_host(kernel);
    let restart = notebook.restart_kernel(surface, size(), at(5));
    assert_eq!(restart.map(|_| ()).unwrap_err().code, ErrorCode::Busy);
    let plan = notebook.end_kernel(kernel, at(5)).expect("ended while waiting");
    assert!(matches!(notebook.live(kernel).session().state(), KernelState::Ending(_)));
    assert!(commands(&plan).is_empty(), "nothing reaches a host that is not found yet");
    notebook.reconnecting(kernel);
    let found = HostStatus { launched: true, next_seq: 2, ..fresh(kernel) };
    let plan = notebook.host_connected(kernel, &found, console_protocol::host::V1_1, at(6));
    assert_eq!(commands(&plan), [HostCommand::Terminate], "the end reaches the host once found");
}

fn background(burst: u64, first_line: u64, texts: &[&str]) -> HostEvent {
    HostEvent::Output {
        stream: OutputStream::Background(burst),
        first_line,
        lines: texts.iter().map(|text| line(text)).collect(),
        at: Timestamp(20),
    }
}

fn output_cells(notebook: &Notebook, document: DocumentId) -> Vec<CellId> {
    let doc = notebook.document(document).unwrap();
    doc.cells().iter().filter(|c| matches!(c.kind, CellKind::Output(_))).map(|c| c.id).collect()
}

/// Review M1-04 round 2, item 1 (spec §4.5 rules 1-2): the burst number is stored with its
/// cell. After a daemon restart, resent lines of the same burst continue its cell; the next
/// burst gets a cell of its own and none of its lines is taken for a stored one.
#[test]
fn a_restored_burst_cell_continues_its_burst_and_the_next_burst_gets_a_new_cell() {
    for next_burst in [false, true] {
        let (mut notebook, surface, document) = notebook(KernelLevel::Full);
        let kernel = started(&mut notebook, surface);
        hello(&mut notebook, kernel);
        let plan = notebook.host_event(kernel, 2, background(1, 0, &["a", "b"]), 0, at(10));
        let cell = output_cells(&notebook, document)[0];
        let stored = commits(&plan)
            .iter()
            .flat_map(|c| c.writes.iter())
            .any(|w| matches!(w, Write::OutputBurst(c, 1) if *c == cell));
        assert!(stored, "the burst number is stored with its cell");

        // Restored with its two lines and its burst number.
        let record = notebook.live(kernel).record();
        notebook.kernels.remove(&kernel);
        let mut size = StreamSize::default();
        size.append(0, &[line("a"), line("b")]).unwrap();
        notebook
            .restore_kernel(&record, 2, |_| Ok(size), |c| Ok((c == cell).then_some(1)))
            .expect("restored");
        let status = HostStatus { launched: true, next_seq: 3, run: None, ..fresh(kernel) };
        notebook.host_connected(kernel, &status, HOST, at(11));

        let event = if next_burst {
            background(2, 0, &["x", "y", "z"])
        } else {
            background(1, 0, &["a", "b", "c"])
        };
        let plan = notebook.host_event(kernel, 3, event, 0, at(12));
        let appended: Vec<(OutputSource, u64, usize)> = plan
            .steps()
            .iter()
            .filter_map(|s| match s {
                Step::Append { source, first_line, lines, .. } => {
                    Some((*source, *first_line, lines.len()))
                }
                _ => None,
            })
            .collect();
        let cells = output_cells(&notebook, document);
        if next_burst {
            assert_eq!(cells.len(), 2, "a cell of its own");
            let new = cells[1];
            assert_eq!(appended, vec![(OutputSource::Cell(new), 0, 3)], "all of its lines");
            let doc = notebook.document(document).unwrap();
            assert!(doc.cell(cell).unwrap().output().unwrap().sealed, "the stored burst ended");
        } else {
            assert_eq!(cells, vec![cell], "the same burst, the same cell");
            assert_eq!(appended.len(), 1);
            assert_eq!(appended[0].0, OutputSource::Cell(cell));
        }
    }
}

/// Review M1-04 round 3, item 2: with a run in progress, no queued run was handed over: a
/// restored session lost before its host connected withdraws its whole queue.
#[test]
fn a_restored_session_with_a_run_in_progress_withdraws_its_queue_when_lost() {
    let (mut notebook, surface, document) = notebook(KernelLevel::Full);
    let kernel = started(&mut notebook, surface);
    hello(&mut notebook, kernel);
    let (one, _) = submit(&mut notebook, document, "one");
    let (two, _) = submit(&mut notebook, document, "two");
    notebook.host_event(
        kernel,
        2,
        HostEvent::RunStarted { run: one, at: Timestamp(5), cwd: None, type_ahead_discarded: 0 },
        0,
        at(5),
    );
    let record = notebook.live(kernel).record();
    notebook.kernels.remove(&kernel);
    notebook
        .restore_kernel(&record, 2, |_| Ok(StreamSize::default()), |_| Ok(None))
        .expect("restored");
    notebook.host_failed(kernel, HostFailure::Lost, at(8));
    let doc = notebook.document(document).unwrap();
    assert_eq!(doc.run(one).unwrap().status, RunStatus::Interrupted);
    assert!(doc.run(two).is_none(), "never handed over: withdrawn");
}

/// Review M1-04 round 3, item 3: an output cell stored before burst numbers were continues
/// with lines that go on where its lines end, and takes that burst's number; other lines get a
/// cell of their own.
#[test]
fn a_cell_without_a_burst_number_continues_where_its_lines_end() {
    for continues in [true, false] {
        let (mut notebook, surface, document) = notebook(KernelLevel::Full);
        let kernel = started(&mut notebook, surface);
        hello(&mut notebook, kernel);
        notebook.host_event(kernel, 2, background(1, 0, &["a", "b"]), 0, at(10));
        let cell = output_cells(&notebook, document)[0];
        let record = notebook.live(kernel).record();
        notebook.kernels.remove(&kernel);
        let mut size = StreamSize::default();
        size.append(0, &[line("a"), line("b")]).unwrap();
        // As a schema v2 store holds it: no burst number.
        notebook.restore_kernel(&record, 2, |_| Ok(size), |_| Ok(None)).expect("restored");
        let status = HostStatus { launched: true, next_seq: 3, run: None, ..fresh(kernel) };
        notebook.host_connected(kernel, &status, HOST, at(11));
        let event = if continues { background(1, 2, &["c"]) } else { background(2, 0, &["x"]) };
        let plan = notebook.host_event(kernel, 3, event, 0, at(12));
        let cells = output_cells(&notebook, document);
        if continues {
            assert_eq!(cells, vec![cell]);
            let stored = commits(&plan)
                .iter()
                .flat_map(|c| c.writes.iter())
                .any(|w| matches!(w, Write::OutputBurst(c, 1) if *c == cell));
            assert!(stored, "the cell takes the burst's number");
        } else {
            assert_eq!(cells.len(), 2, "another burst: a cell of its own");
        }
    }
}

/// Review M1-04 round 3, item 4: a session waiting for the registry refuses an interrupt; one
/// later found lost ends from what it is now (a run queued while it waited is withdrawn, not
/// left queued as at load), with the reason from the boot time.
#[test]
fn a_waiting_session_refuses_interrupts_and_ends_from_what_it_is_when_found_lost() {
    let (mut notebook, surface, document) = notebook(KernelLevel::Full);
    let kernel = started(&mut notebook, surface);
    hello(&mut notebook, kernel);
    let (one, _) = submit(&mut notebook, document, "one");
    notebook.host_event(
        kernel,
        2,
        HostEvent::RunStarted { run: one, at: Timestamp(5), cwd: None, type_ahead_discarded: 0 },
        0,
        at(5),
    );
    let record = notebook.live(kernel).record();
    notebook.kernels.remove(&kernel);
    notebook
        .restore_kernel(&record, 2, |_| Ok(StreamSize::default()), |_| Ok(None))
        .expect("restored");
    notebook.await_host(kernel);
    let interrupt = Request::InterruptRun(pb::InterruptRun {
        document: document.to_bytes().to_vec(),
        run: one.to_bytes().to_vec(),
    });
    assert_eq!(notebook.serve(&interrupt, at(6)).unwrap().unwrap_err().code, ErrorCode::Busy);
    let (late, _) = submit(&mut notebook, document, "submitted while waiting");

    let plan = notebook.lost_at_start(record, Some(Timestamp(50)), at(60));
    let doc = notebook.document(document).unwrap();
    assert_eq!(doc.run(one).unwrap().status, RunStatus::Interrupted);
    assert!(doc.run(late).is_none(), "withdrawn");
    assert!(doc.cells().iter().any(|c| matches!(
        c.kind,
        CellKind::System(SystemNotice::SessionEnded { reason: LostReason::SystemRestart, .. })
    )));
    let written = commits(&plan)
        .into_iter()
        .flat_map(|c| c.writes.iter())
        .find_map(|w| match w {
            Write::UpdateKernel(r) if r.info.id == kernel => Some(r.clone()),
            _ => None,
        })
        .expect("the record is written");
    assert_eq!(written.info.state, KernelState::Lost(LostReason::SystemRestart));
}

/// Spec §6.10, §6.8, Scenario P (host 1.3): a WSL2 kernel's hello says how it runs, which the
/// session keeps for clients; a lost VM makes the session `Lost(WslStopped)` with its run
/// interrupted and the "Session ended — WSL stopped" notice; a restart is offered as for any
/// final session.
#[test]
fn a_wsl_kernel_says_how_it_runs_and_a_stopped_vm_loses_it() {
    use console_domain::kernel::{WslFallbackReason, WslIdentity, WslKernel};
    let (mut notebook, surface, document) = notebook(KernelLevel::Full);
    let profile = notebook.surfaces[&surface].profile;
    let launch = &mut notebook.profiles.get_mut(&profile).unwrap().launch;
    launch.env = ExecEnv::Wsl { distro: "Ubuntu".into() };
    launch.program = String::new();
    let kernel = started(&mut notebook, surface);
    let identity = WslIdentity { user: "runner".into(), shell: "/bin/bash".into() };
    let wsl = WslKernel { identity: Some(identity), fallback: None };
    let cwd = Some(console_domain::env::EnvPath::Wsl {
        distro: "Ubuntu".into(),
        path: "/home/runner".into(),
    });
    let hello = HostEvent::KernelHello { level: KernelLevel::Full, cwd, wsl: Some(wsl.clone()) };
    notebook.host_event(kernel, 1, hello, 0, at(4));
    assert_eq!(notebook.live(kernel).session().info().wsl, Some(wsl));
    let (run, _) = submit(&mut notebook, document, "sleep 100");
    let started =
        HostEvent::RunStarted { run, at: Timestamp(5), cwd: None, type_ahead_discarded: 0 };
    notebook.host_event(kernel, 2, started, 0, at(5));
    let lost = HostEvent::KernelLost { reason: LostReason::WslStopped, at: Timestamp(6) };
    notebook.host_event(kernel, 3, lost, 0, at(6));
    assert_eq!(notebook.live(kernel).session().state(), KernelState::Lost(LostReason::WslStopped));
    let doc = notebook.document(document).unwrap();
    assert_eq!(doc.run(run).unwrap().status, RunStatus::Interrupted);
    assert!(doc.cells().iter().any(|cell| matches!(
        cell.kind,
        CellKind::System(SystemNotice::SessionEnded { reason: LostReason::WslStopped, .. })
    )));
    // A new kernel session of the surface; it learns again how it runs: here in fallback mode.
    let (info, plan) = notebook.restart_kernel(surface, size(), at(7)).unwrap();
    let new = info.id;
    assert!(effects(&plan).iter().any(|e| matches!(e, Effect::StartHost(id) if *id == new)));
    assert_eq!(info.wsl, None);
    notebook.host_connected(new, &fresh(new), HOST, at(8));
    let fallback = WslKernel { identity: None, fallback: Some(WslFallbackReason::NotShipped) };
    let hello = HostEvent::KernelHello { level: KernelLevel::Raw, cwd: None, wsl: Some(fallback) };
    notebook.host_event(new, 1, hello, 0, at(9));
    let info = notebook.live(new).session().info();
    assert_eq!(info.level, KernelLevel::Raw);
    assert_eq!(info.wsl.and_then(|wsl| wsl.fallback), Some(WslFallbackReason::NotShipped));
}

/// Client protocol 2.3 in the notebook.
#[path = "features_tests.rs"]
mod features;

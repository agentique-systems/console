//! Tests for the shared protocol pieces: domain ↔ wire round trips and their validation, the
//! handshake, typed errors, and frame limits (spec §2, §7.2, §7.3, §7.4).

use std::path::PathBuf;

use bytes::{BufMut, BytesMut};
use console_domain::completion::{CompletionItem, CompletionKind, CompletionSource};
use console_domain::document::{
    Cell, CellKind, CommandCell, DocumentChange, OutputCell, SystemNotice,
};
use console_domain::env::{EnvPath, ExecEnv};
use console_domain::history::HistoryEntry;
use console_domain::ids::{
    CellId, DocumentId, KernelSessionId, PaneId, ProfileId, RunId, SurfaceId, ViewId, WorkspaceId,
};
use console_domain::input::{
    InputEvent, Key, KeyAction, KeyEvent, Modifiers, MouseAction, MouseButton, MouseEvent,
    NamedKey, PastePart,
};
use console_domain::kernel::{
    FailureReason, KernelExit, KernelLevel, KernelSessionInfo, KernelState, LaunchSpec, LostReason,
    Profile, TerminalSize, WslFallbackReason, WslIdentity, WslKernel,
};
use console_domain::output::{
    Color, LineKind, Link, LogicalLine, OutputRemoval, OutputSize, OutputSource, Style, StyleFlags,
    StyleRun, StyledText, Underline,
};
use console_domain::run::{Run, RunMarks, RunOrigin, RunStatus};
use console_domain::screen::{
    Cursor, CursorShape, MouseTracking, ScreenModes, ScreenRow, ScreenUpdate,
};
use console_domain::time::Timestamp;
use console_domain::workspace::{Edge, LayoutNode, Pane, ScrollAnchor, Surface, View, Workspace};
use proptest::prelude::*;
use prost::Message;

use super::convert::{ConvertError, completion_items_to_wire, id, optional_id};
use super::error::{ErrorCode, ErrorReason, RemoteError};
use super::handshake::{
    ClientKind, DaemonInstanceId, HandshakeError, MAX_HANDSHAKE_LIST_LEN, accept_hello, check_ack,
    hello, hello_ack, refusal,
};
use super::{MAX_FRAME_LEN, codec, pb};
use crate::endpoint::Channel;
use crate::frame::FrameError;
use crate::version::ProtocolVersion;

fn round_trip<D, W>(value: &D) -> D
where
    D: std::fmt::Debug + PartialEq,
    for<'a> W: TryFrom<&'a D, Error = ConvertError>,
    W: Message + Default + PartialEq + std::fmt::Debug,
    D: TryFrom<W, Error = ConvertError>,
{
    let wire = W::try_from(value).expect("encodes");
    // Through bytes, as on a connection.
    let decoded = W::decode(wire.encode_to_vec().as_slice()).expect("decodes");
    assert_eq!(decoded, wire);
    D::try_from(decoded).expect("converts back")
}

fn launch() -> LaunchSpec {
    LaunchSpec {
        env: ExecEnv::Wsl { distro: "Ubuntu".into() },
        program: "/bin/bash".into(),
        args: vec!["-l".into()],
        cwd: Some(EnvPath::Wsl { distro: "Ubuntu".into(), path: "/home/u".into() }),
        env_overrides: vec![("LANG".into(), "C.UTF-8".into())],
        level: KernelLevel::Full,
    }
}

fn size() -> TerminalSize {
    TerminalSize::new(120, 40).unwrap()
}

fn styled() -> StyledText {
    let bold = Style {
        fg: Color::Indexed(1),
        bg: Color::Rgb(1, 2, 3),
        flags: StyleFlags::BOLD,
        ..Style::default()
    };
    let curly = Style {
        underline: Underline::Curly,
        underline_color: Color::Rgb(255, 0, 0),
        ..Style::default()
    };
    StyledText::new(
        "error: héllo https://x.dev".into(),
        vec![StyleRun { len: 6, style: bold }, StyleRun { len: 7, style: curly }],
        vec![Link { start: 14, len: 13, uri: "https://x.dev".into() }],
    )
    .unwrap()
}

#[test]
fn ids_are_required_16_byte_uuid_v7_values() {
    let run = RunId::new();
    assert_eq!(id::<RunId>("run", &run.to_bytes()), Ok(run));
    assert_eq!(id::<RunId>("run", &[]), Err(ConvertError::Missing("run")));
    assert!(matches!(id::<RunId>("run", &[1; 15]), Err(ConvertError::BadId { field: "run", .. })));
    assert!(
        matches!(id::<RunId>("run", &[0; 16]), Err(ConvertError::BadId { .. })),
        "not a UUIDv7"
    );
    assert_eq!(optional_id::<CellId>("after", &[]), Ok(None));
}

#[test]
fn environments_paths_launch_specs_and_profiles_round_trip() {
    assert_eq!(round_trip::<LaunchSpec, pb::LaunchSpec>(&launch()), launch());
    let host = LaunchSpec {
        env: ExecEnv::Host,
        cwd: Some(EnvPath::Host(PathBuf::from("C:\\src"))),
        level: KernelLevel::Prompt,
        ..launch()
    };
    assert_eq!(round_trip::<LaunchSpec, pb::LaunchSpec>(&host), host);
    let profile = Profile { id: ProfileId::new(), name: "Ubuntu (WSL)".into(), launch: launch() };
    assert_eq!(round_trip::<Profile, pb::Profile>(&profile), profile);
}

#[test]
fn launch_specs_are_validated_on_decode() {
    let mut wire = pb::LaunchSpec::try_from(&launch()).unwrap();
    wire.level = pb::KernelLevel::Unspecified as i32;
    assert_eq!(LaunchSpec::try_from(wire.clone()), Err(ConvertError::UnknownEnum("level")));
    wire.level = pb::KernelLevel::Full as i32;
    wire.cwd = Some(pb::EnvPath { wsl_distro: String::new(), path: "C:\\src".into() });
    assert!(
        matches!(LaunchSpec::try_from(wire), Err(ConvertError::Invalid { .. })),
        "a host cwd for a WSL kernel"
    );
}

#[test]
fn kernel_states_and_session_info_round_trip_and_reject_mixed_fields() {
    let run = RunId::new();
    for state in [
        KernelState::Starting,
        KernelState::Idle,
        KernelState::Busy(run),
        KernelState::Ending(Some(run)),
        KernelState::Ending(None),
        KernelState::Ended(KernelExit::Code(3)),
        KernelState::Ended(KernelExit::Signal(9)),
        KernelState::Ended(KernelExit::Unknown),
        KernelState::Failed(FailureReason::AccessDenied),
        KernelState::Lost(LostReason::WslStopped),
    ] {
        let wire = pb::KernelState::from(state);
        assert_eq!(KernelState::try_from(wire), Ok(state));
    }
    let mut busy_without_run = pb::KernelState::from(KernelState::Busy(run));
    busy_without_run.run.clear();
    assert!(KernelState::try_from(busy_without_run).is_err());
    let mut idle_with_run = pb::KernelState::from(KernelState::Idle);
    idle_with_run.run = run.to_bytes().to_vec();
    assert!(KernelState::try_from(idle_with_run).is_err());
    let mut lost = pb::KernelState::from(KernelState::Lost(LostReason::HostLost));
    lost.lost = 0;
    assert_eq!(KernelState::try_from(lost), Err(ConvertError::UnknownEnum("lost")));

    let info = KernelSessionInfo {
        id: KernelSessionId::new(),
        surface: SurfaceId::new(),
        launch: launch(),
        level: KernelLevel::Prompt,
        state: KernelState::Busy(run),
        size: size(),
        cwd: Some(EnvPath::Wsl { distro: "Ubuntu".into(), path: "/tmp".into() }),
        fallback_run: Some(RunId::new()),
        wsl: None,
    };
    assert_eq!(round_trip::<KernelSessionInfo, pb::KernelSessionInfo>(&info), info);
    let none = KernelSessionInfo { fallback_run: None, ..info.clone() };
    assert_eq!(round_trip::<KernelSessionInfo, pb::KernelSessionInfo>(&none), none);
    // Spec §6.10: how a WSL2 kernel runs reaches clients: through its agent as a user, or in
    // fallback mode and why.
    let agent = WslKernel {
        identity: Some(WslIdentity { user: "dev".into(), shell: "/bin/bash".into() }),
        fallback: None,
    };
    let fallback = WslKernel { identity: None, fallback: Some(WslFallbackReason::RootUser) };
    for wsl in [agent, fallback] {
        let with = KernelSessionInfo { wsl: Some(wsl), ..info.clone() };
        assert_eq!(round_trip::<KernelSessionInfo, pb::KernelSessionInfo>(&with), with);
    }
    // An identity out of bounds is left out; a fallback with an identity is refused.
    let odd = WslKernel {
        identity: Some(WslIdentity { user: "a\u{7}".into(), shell: "/bin/sh".into() }),
        fallback: None,
    };
    let sent =
        pb::KernelSessionInfo::try_from(&KernelSessionInfo { wsl: Some(odd), ..info.clone() })
            .unwrap();
    assert_eq!(sent.wsl.as_ref().map(|wsl| wsl.user.as_str()), Some(""));
    let both = pb::KernelWsl {
        user: "dev".into(),
        shell: "/bin/sh".into(),
        fallback: Some(pb::WslFallback {
            mode: pb::WslFallbackMode::WslExe as i32,
            reason: pb::WslFallbackReason::RootUser as i32,
        }),
    };
    let refused = pb::KernelSessionInfo { wsl: Some(both), ..sent.clone() };
    assert!(KernelSessionInfo::try_from(refused).is_err());
    // A fallback of a mode or reason this build does not know reads as one of an unknown
    // reason; the rest of the session info is read (security review, M3-14).
    let later = pb::KernelWsl {
        user: String::new(),
        shell: String::new(),
        fallback: Some(pb::WslFallback { mode: 5, reason: 99 }),
    };
    let read = KernelSessionInfo::try_from(pb::KernelSessionInfo { wsl: Some(later), ..sent })
        .expect("readable");
    let fallback = WslKernel { identity: None, fallback: Some(WslFallbackReason::Unknown) };
    assert_eq!(read.wsl, Some(fallback));
    assert!(TerminalSize::try_from(pb::TerminalSize { cols: 70_000, rows: 24 }).is_err());
    assert!(TerminalSize::try_from(pb::TerminalSize { cols: 10, rows: 24 }).is_err());
}

#[test]
fn workspaces_views_layouts_and_surfaces_round_trip() {
    let ws = Workspace {
        views: vec![ViewId::new(), ViewId::new()],
        revision: 7,
        ..Workspace::new(
            WorkspaceId::new(),
            "Backend".into(),
            vec![EnvPath::Host(PathBuf::from("C:\\src"))],
        )
        .unwrap()
    };
    assert_eq!(round_trip::<Workspace, pb::Workspace>(&ws), ws);

    let (a, b, c) =
        (Pane::new(SurfaceId::new()), Pane::new(SurfaceId::new()), Pane::new(SurfaceId::new()));
    let mut layout = LayoutNode::single(a.clone());
    layout.split(a.id, Edge::Right, b.clone()).unwrap();
    layout.split(b.id, Edge::Bottom, c).unwrap();
    let anchored = layout.pane_mut(a.id).unwrap();
    anchored.scroll = Some(ScrollAnchor { cell: CellId::new(), line: 4 });
    anchored.follow = false;
    let mut view = View::new(ViewId::new(), ws.id, "Development".into(), Some(layout)).unwrap();
    view.revision = 12;
    view.archived_at = Some(Timestamp(99));
    let back =
        View::try_from(pb::View::decode(pb::View::from(&view).encode_to_vec().as_slice()).unwrap())
            .unwrap();
    assert_eq!(back, view);
    let empty = View::new(ViewId::new(), ws.id, "Empty".into(), None).unwrap();
    assert_eq!(View::try_from(pb::View::from(&empty)).unwrap(), empty);

    // A non-canonical layout is refused (spec §3.9).
    let mut wire = pb::View::from(&empty);
    wire.layout = Some(pb::LayoutNode {
        node: Some(pb::layout_node::Node::Split(pb::Split {
            axis: pb::Axis::Vertical as i32,
            children: Vec::new(),
        })),
    });
    assert!(View::try_from(wire).is_err());

    let mut surface =
        Surface::new(SurfaceId::new(), "API".into(), DocumentId::new(), ProfileId::new()).unwrap();
    assert_eq!(Surface::try_from(pb::Surface::from(&surface)).unwrap(), surface);
    surface.kernel = Some(KernelSessionId::new());
    assert_eq!(Surface::try_from(pb::Surface::from(&surface)).unwrap(), surface);
}

#[test]
fn cells_of_every_kind_and_changes_round_trip() {
    let kernel = KernelSessionId::new();
    let held = OutputCell {
        kernel_session: kernel,
        started_at: Timestamp(5),
        output: OutputSize {
            lines: 3,
            bytes: 40,
            longest_line_cells: 20,
            first_line: 1,
            removed: Some(OutputRemoval::Cleared),
        },
        sealed: true,
    };
    let cells = [
        CellKind::Command(CommandCell {
            text: "cargo test".into(),
            draft: Some("cargo test parser".into()),
            runs: vec![RunId::new()],
            imported: false,
        }),
        CellKind::Command(CommandCell {
            text: "Get-Process".into(),
            imported: true,
            ..CommandCell::default()
        }),
        CellKind::Command(CommandCell::default()),
        CellKind::Markdown { source: "## Deploy\n\nRun after the release.".into() },
        CellKind::Output(held),
        CellKind::System(SystemNotice::KernelRestarted { kernel_session: kernel }),
        CellKind::System(SystemNotice::SessionEnded {
            kernel_session: kernel,
            reason: LostReason::SystemRestart,
        }),
        CellKind::System(SystemNotice::StartupOutput(held)),
    ];
    for kind in cells {
        let cell = Cell { id: CellId::new(), kind, revision: 3 };
        let wire = pb::Cell::from(&cell);
        assert_eq!(
            Cell::try_from(pb::Cell::decode(wire.encode_to_vec().as_slice()).unwrap()),
            Ok(cell.clone())
        );
        for change in [
            DocumentChange::CellInserted { after: Some(CellId::new()), cell: cell.clone() },
            DocumentChange::CellInserted { after: None, cell: cell.clone() },
            DocumentChange::CellUpdated(cell.clone()),
        ] {
            assert_eq!(round_trip::<DocumentChange, pb::DocumentChange>(&change), change);
        }
    }
    for change in [
        DocumentChange::CellMoved { cell: CellId::new(), after: None },
        DocumentChange::CellDeleted(CellId::new()),
        DocumentChange::RunRemoved(RunId::new()),
        DocumentChange::RunUpdated(finished_run(RunStatus::Failed(101))),
    ] {
        assert_eq!(round_trip::<DocumentChange, pb::DocumentChange>(&change), change);
    }
    let invalid = pb::Cell {
        revision: 0,
        ..pb::Cell::from(&Cell {
            id: CellId::new(),
            kind: CellKind::Markdown { source: String::new() },
            revision: 1,
        })
    };
    assert!(Cell::try_from(invalid).is_err(), "revision 0");
}

fn finished_run(status: RunStatus) -> Run {
    Run {
        id: RunId::new(),
        cell: CellId::new(),
        kernel_session: KernelSessionId::new(),
        execution_number: Some(4),
        submitted_text: "cargo build --release".into(),
        origin: RunOrigin::Runbook,
        verified: true,
        status,
        started_at: Some(Timestamp(1_000)),
        ended_at: Some(Timestamp(39_200)),
        cwd_before: Some(EnvPath::Host(PathBuf::from("C:\\src\\api"))),
        cwd_after: Some(EnvPath::Host(PathBuf::from("C:\\src\\api"))),
        output: OutputSize { lines: 2, bytes: 80, longest_line_cells: 50, ..OutputSize::default() },
        interactive: false,
        type_ahead_discarded: 3,
        marks: RunMarks { pinned: true, bookmarked: false },
    }
}

#[test]
fn runs_round_trip_with_their_status_and_exit_code() {
    for status in [
        RunStatus::Succeeded,
        RunStatus::Failed(101),
        RunStatus::Failed(-1073741819),
        RunStatus::Unknown,
        RunStatus::Interrupted,
    ] {
        let run = finished_run(status);
        assert_eq!(round_trip::<Run, pb::Run>(&run), run);
    }
    let queued = Run::queued(
        RunId::new(),
        CellId::new(),
        KernelSessionId::new(),
        String::new(),
        RunOrigin::User,
    )
    .unwrap();
    assert_eq!(round_trip::<Run, pb::Run>(&queued), queued);
    let mut early = pb::Run::try_from(&queued).unwrap();
    early.type_ahead_discarded = 1;
    assert!(
        matches!(Run::try_from(early), Err(ConvertError::Invalid { .. })),
        "discarded type-ahead is counted when the run starts (spec §4.4 item 4)"
    );

    let mut wire = pb::Run::try_from(&finished_run(RunStatus::Failed(2))).unwrap();
    wire.exit_code = 0;
    assert_eq!(
        Run::try_from(wire.clone()),
        Err(ConvertError::OutOfRange("exit_code")),
        "FAILED needs a code"
    );
    wire.status = pb::RunStatus::Succeeded as i32;
    wire.exit_code = 1;
    assert_eq!(
        Run::try_from(wire.clone()),
        Err(ConvertError::OutOfRange("exit_code")),
        "only FAILED has a code"
    );
    wire.exit_code = 0;
    wire.ended_at_ms = None;
    assert!(
        matches!(Run::try_from(wire), Err(ConvertError::Invalid { .. })),
        "a finished run has an end"
    );
}

#[test]
fn output_lines_sources_and_sizes_round_trip() {
    let line = LogicalLine::segment(styled(), 26, true);
    assert_eq!(LogicalLine::try_from(pb::Line::from(&line)), Ok(line));
    for source in [OutputSource::Run(RunId::new()), OutputSource::Cell(CellId::new())] {
        assert_eq!(OutputSource::try_from(pb::OutputSource::from(source)), Ok(source));
    }
    let bad = pb::OutputSize { lines: 1, first_line: 2, ..Default::default() };
    assert!(OutputSize::try_from(bad).is_err());
    let mut wire = pb::Line::from(&LogicalLine::segment(styled(), 1, false));
    wire.text.push('\u{1b}');
    assert!(LogicalLine::try_from(wire).is_err(), "no control characters reach a client");
    let mut wire = pb::Line::from(&LogicalLine::default());
    wire.text = "x".into();
    wire.styles =
        vec![pb::StyleRun { len: 1, style: Some(pb::Style { flags: 256, ..Default::default() }) }];
    assert_eq!(LogicalLine::try_from(wire), Err(ConvertError::OutOfRange("flags")));
}

#[test]
fn cleared_markers_are_lines_of_their_own() {
    // Spec §5.3: "a 'cleared here' marker is recorded"; line indexes stay append-only.
    let marker = LogicalLine::cleared();
    let wire = pb::Line::from(&marker);
    assert_eq!(wire.kind, pb::LineKind::Cleared as i32);
    let decoded = pb::Line::decode(wire.encode_to_vec().as_slice()).unwrap();
    assert_eq!(LogicalLine::try_from(decoded), Ok(marker));
    // A marker carries nothing but its kind; an unknown kind is refused.
    let with_text = pb::Line { text: "x".into(), ..wire.clone() };
    assert!(matches!(LogicalLine::try_from(with_text), Err(ConvertError::Invalid { .. })));
    let continued = pb::Line { continues: true, ..wire.clone() };
    assert!(matches!(LogicalLine::try_from(continued), Err(ConvertError::Invalid { .. })));
    // A kind of a later minor reads as a marker without text, whatever it carries, and passes
    // on unchanged.
    let unknown = pb::Line { kind: 9, text: "x".into(), cells: 1, continues: true, ..wire.clone() };
    let read = LogicalLine::try_from(unknown).unwrap();
    assert_eq!(read, LogicalLine { kind: LineKind::Other(9), ..LogicalLine::default() });
    assert!(read.is_marker());
    assert_eq!(pb::Line::from(&read).kind, 9);
    // A 2.0 receiver ignores the kind and sees an empty line; a 2.0 sender's lines are text.
    let text = pb::Line { text: "x".into(), cells: 1, ..pb::Line::default() };
    assert_eq!(LogicalLine::try_from(text).unwrap().kind, LineKind::Text);
    assert!(wire.text.is_empty() && wire.styles.is_empty() && wire.links.is_empty());
}

#[test]
fn screen_updates_round_trip() {
    let update = ScreenUpdate {
        run: RunId::new(),
        reset: true,
        size: size(),
        alternate: true,
        cursor: Cursor { col: 4, row: 39, visible: true, shape: CursorShape::Bar, blinking: true },
        modes: ScreenModes {
            reverse_video: true,
            mouse: MouseTracking::Motion,
            bracketed_paste: true,
        },
        title: Some("vim notes.txt".into()),
        cwd: Some(EnvPath::Host(PathBuf::from("/srv"))),
        rows: vec![(0, ScreenRow { text: styled(), wrapped: true }), (39, ScreenRow::default())],
        more: true,
    };
    let through = |u: &ScreenUpdate| {
        let wire = pb::ScreenUpdate::from(u);
        ScreenUpdate::try_from(pb::ScreenUpdate::decode(wire.encode_to_vec().as_slice()).unwrap())
    };
    assert_eq!(through(&update), Ok(update.clone()));
    let plain = ScreenUpdate {
        title: None,
        cwd: None,
        rows: Vec::new(),
        reset: false,
        more: false,
        ..update
    };
    assert_eq!(through(&plain), Ok(plain));
}

fn input_event() -> impl Strategy<Value = InputEvent> {
    let modifiers = (0u16..(1 << 11)).prop_map(|bits| Modifiers::from_bits(bits).unwrap());
    let named = prop_oneof![
        Just(NamedKey::Escape),
        Just(NamedKey::Enter),
        Just(NamedKey::KeypadEnter),
        Just(NamedKey::KeypadBegin),
        Just(NamedKey::PageDown),
        Just(NamedKey::Menu),
        Just(NamedKey::ShiftLeft),
        Just(NamedKey::SuperRight),
        Just(NamedKey::MediaRecord),
        Just(NamedKey::VolumeMute),
        (71i32..10_000).prop_map(NamedKey::Other),
    ];
    let printable = any::<char>().prop_filter("printable", |c| !c.is_control());
    let key = prop_oneof![
        (printable.clone(), proptest::option::of(printable))
            .prop_map(|(c, shifted)| (Key::Char(c), shifted)),
        named.prop_map(|named| (Key::Named(named), None::<char>)),
        (1u8..=35).prop_map(|n| (Key::Function(n), None::<char>)),
    ];
    let windows_vk = proptest::option::of(1u16..=0xFE);
    let action =
        prop_oneof![Just(KeyAction::Press), Just(KeyAction::Repeat), Just(KeyAction::Release)];
    let text = "[a-zA-Z0-9 äöüß@€日本]{0,4}";
    let button = prop_oneof![
        Just(MouseButton::Left),
        Just(MouseButton::Right),
        Just(MouseButton::WheelDown),
        Just(MouseButton::Forward),
    ];
    prop_oneof![
        (key, action, modifiers.clone(), text, proptest::option::of(any::<u16>()), windows_vk)
            .prop_map(|((key, shifted), action, modifiers, text, physical, windows_vk)| {
                InputEvent::Key(KeyEvent {
                    key,
                    action,
                    modifiers,
                    text,
                    physical,
                    shifted,
                    windows_vk,
                })
            }),
        "[a-z日本]{1,8}".prop_map(InputEvent::Text),
        (".{1,64}", any::<bool>(), any::<bool>())
            .prop_map(|(text, first, last)| InputEvent::Paste(PastePart { text, first, last })),
        (button, 0u16..1000, 0u16..500, modifiers).prop_map(|(button, col, row, modifiers)| {
            InputEvent::Mouse(MouseEvent {
                action: MouseAction::Press,
                button: Some(button),
                col,
                row,
                modifiers,
            })
        }),
        (0u16..1000, 0u16..500).prop_map(|(col, row)| {
            InputEvent::Mouse(MouseEvent {
                action: MouseAction::Move,
                button: None,
                col,
                row,
                modifiers: Modifiers::empty(),
            })
        }),
        any::<bool>().prop_map(InputEvent::Focus),
    ]
}

proptest! {
    /// Spec §5.5: every key, text, paste, mouse, and focus event survives the wire unchanged.
    #[test]
    fn input_events_round_trip(event in input_event()) {
        let wire = pb::InputEvent::from(&event);
        let decoded = pb::InputEvent::decode(wire.encode_to_vec().as_slice()).unwrap();
        prop_assert_eq!(InputEvent::try_from(decoded), Ok(event));
    }

    /// Spec §7.4: styled text with any runs and links survives the wire unchanged.
    #[test]
    fn styled_lines_round_trip(
        words in proptest::collection::vec("[a-zé日 ]{1,6}", 0..12),
        colors in proptest::collection::vec((any::<u8>(), any::<u8>(), any::<u8>(), any::<u8>()), 0..12),
        cells in any::<u32>(),
        continues in any::<bool>(),
    ) {
        let text: String = words.concat();
        let mut styles = Vec::new();
        let mut links = Vec::new();
        let mut offset = 0u32;
        for (i, (word, (a, r, g, b))) in words.iter().zip(colors).enumerate() {
            let len = u32::try_from(word.len()).unwrap();
            let style = Style {
                fg: if a.is_multiple_of(3) { Color::Indexed(a) } else { Color::Rgb(r, g, b) },
                bg: if a.is_multiple_of(2) { Color::Default } else { Color::Rgb(b, g, r) },
                flags: StyleFlags::from_bits(a),
                ..Style::default()
            };
            styles.push(StyleRun { len, style });
            if i.is_multiple_of(2) {
                links.push(Link { start: offset, len, uri: format!("file:///tmp/{i}") });
            }
            offset += len;
        }
        let line = LogicalLine::segment(StyledText::new(text, styles, links).unwrap(), cells, continues);
        let wire = pb::Line::from(&line);
        let decoded = pb::Line::decode(wire.encode_to_vec().as_slice()).unwrap();
        prop_assert_eq!(LogicalLine::try_from(decoded), Ok(line));
    }
}

#[test]
fn named_keys_of_a_later_minor_decode_as_keys_that_produce_nothing() {
    use super::convert::{
        is_c2_0_named_key, named_key_from_wire, named_key_to_wire, needs_c2_2_keys,
    };
    use console_domain::input::KNOWN_NAMED_KEY_VALUES;
    // The C-2.1 lesson: an unknown enum value never invalidates a whole message.
    let mut wire = pb::KeyEvent {
        key: Some(pb::key_event::Key::Named(4_000)),
        action: pb::KeyAction::Press as i32,
        ..Default::default()
    };
    let event = |key: &pb::KeyEvent| {
        InputEvent::try_from(pb::InputEvent {
            event: Some(pb::input_event::Event::Key(key.clone())),
        })
    };
    let decoded = event(&wire).expect("an unknown key decodes");
    let InputEvent::Key(key) = &decoded else { panic!("a key event") };
    assert_eq!(key.key, Key::Named(NamedKey::Other(4_000)));
    assert!(needs_c2_2_keys(&decoded));
    // It is passed on with its value.
    assert_eq!(
        pb::InputEvent::from(&decoded).event,
        Some(pb::input_event::Event::Key(wire.clone()))
    );
    wire.key = Some(pb::key_event::Key::Named(-7));
    assert!(event(&wire).is_ok(), "negative values are unknown keys too");
    // UNSPECIFIED is still malformed.
    wire.key = Some(pb::key_event::Key::Named(0));
    assert_eq!(event(&wire), Err(ConvertError::UnknownEnum("named")));
    // The domain's table and the schema agree: every known value is a key of its own, the
    // modifier and media keys are of C-2.2, and the first unknown value is the domain's bound.
    for value in 1..=KNOWN_NAMED_KEY_VALUES {
        let key = named_key_from_wire(value).unwrap();
        assert!(!matches!(key, NamedKey::Other(_)), "{value}");
        assert_eq!(named_key_to_wire(key), value);
        assert_eq!(is_c2_0_named_key(value), value <= 49, "{value}");
    }
    assert_eq!(
        named_key_from_wire(KNOWN_NAMED_KEY_VALUES + 1),
        Ok(NamedKey::Other(KNOWN_NAMED_KEY_VALUES + 1))
    );
    // An unknown key that aliases a known one is refused when checked.
    let alias = InputEvent::Key(KeyEvent {
        key: Key::Named(NamedKey::Other(1)),
        action: KeyAction::Press,
        modifiers: Modifiers::empty(),
        text: String::new(),
        physical: None,
        shifted: None,
        windows_vk: None,
    });
    assert!(matches!(
        InputEvent::try_from(pb::InputEvent::from(&alias)),
        Ok(InputEvent::Key(KeyEvent { key: Key::Named(NamedKey::Escape), .. }))
    ));
    assert!(alias.validate().is_err());
}

#[test]
fn shifted_characters_and_virtual_keys_are_checked_on_receipt() {
    let key = |shifted: Option<u32>, windows_vk: Option<u32>| {
        InputEvent::try_from(pb::InputEvent {
            event: Some(pb::input_event::Event::Key(pb::KeyEvent {
                key: Some(pb::key_event::Key::Char(u32::from('2'))),
                action: pb::KeyAction::Press as i32,
                shifted,
                windows_vk,
                ..Default::default()
            })),
        })
    };
    let InputEvent::Key(two) = key(Some(u32::from('@')), Some(0x32)).unwrap() else {
        panic!("a key event")
    };
    assert_eq!((two.shifted, two.windows_vk), (Some('@'), Some(0x32)));
    assert_eq!(key(Some(0xD800), None), Err(ConvertError::OutOfRange("shifted")));
    assert!(matches!(key(Some(0x1B), None), Err(ConvertError::Invalid { .. })), "a control");
    assert!(matches!(key(None, Some(0)), Err(ConvertError::Invalid { .. })));
    assert!(matches!(key(None, Some(0xFF)), Err(ConvertError::Invalid { .. })));
    assert_eq!(key(None, Some(0x1_0000)), Err(ConvertError::OutOfRange("windows_vk")));
}

#[test]
fn invalid_input_events_are_refused() {
    let mut wire = pb::InputEvent::from(&InputEvent::Focus(true));
    wire.event = Some(pb::input_event::Event::Key(pb::KeyEvent {
        key: Some(pb::key_event::Key::Char(0xD800)),
        action: pb::KeyAction::Press as i32,
        ..Default::default()
    }));
    assert_eq!(
        InputEvent::try_from(wire.clone()),
        Err(ConvertError::OutOfRange("char")),
        "a surrogate is no char"
    );
    if let Some(pb::input_event::Event::Key(key)) = &mut wire.event {
        key.key = Some(pb::key_event::Key::Char(u32::from('a')));
        key.modifiers = 1 << 11;
    }
    assert_eq!(InputEvent::try_from(wire.clone()), Err(ConvertError::OutOfRange("modifiers")));
    if let Some(pb::input_event::Event::Key(key)) = &mut wire.event {
        key.modifiers = 0;
        key.action = pb::KeyAction::Unspecified as i32;
    }
    assert_eq!(InputEvent::try_from(wire), Err(ConvertError::UnknownEnum("action")));
    let press_without_button = pb::InputEvent {
        event: Some(pb::input_event::Event::Mouse(pb::MouseEvent {
            action: pb::MouseAction::Press as i32,
            ..Default::default()
        })),
    };
    assert!(matches!(
        InputEvent::try_from(press_without_button),
        Err(ConvertError::Invalid { .. })
    ));
    assert_eq!(
        InputEvent::try_from(pb::InputEvent::default()),
        Err(ConvertError::Missing("event"))
    );
}

#[test]
fn untrusted_paths_are_validated_when_decoded() {
    // Spec §12.1: paths a kernel or distribution reports are untrusted.
    let ok = pb::EnvPath { wsl_distro: "Ubuntu-22.04".into(), path: "/home/u".into() };
    assert!(EnvPath::try_from(ok).is_ok());
    for bad in [
        pb::EnvPath { wsl_distro: String::new(), path: String::new() },
        pb::EnvPath { wsl_distro: String::new(), path: "C:\\a\u{1b}[2J".into() },
        pb::EnvPath {
            wsl_distro: String::new(),
            path: "x".repeat(console_domain::limits::MAX_PATH_BYTES + 1),
        },
        pb::EnvPath { wsl_distro: "Ubuntu".into(), path: "relative".into() },
        pb::EnvPath { wsl_distro: "bad name".into(), path: "/".into() },
        pb::EnvPath { wsl_distro: "a/../b".into(), path: "/".into() },
    ] {
        assert!(
            matches!(EnvPath::try_from(bad.clone()), Err(ConvertError::Invalid { .. })),
            "{bad:?}"
        );
    }
    assert!(ExecEnv::try_from(pb::ExecEnv { wsl_distro: "x y".into() }).is_err());
    // A run's working directory and a workspace's roots are checked too.
    let mut run = pb::Run::try_from(&finished_run(RunStatus::Succeeded)).unwrap();
    run.cwd_after = Some(pb::EnvPath { wsl_distro: String::new(), path: "a\u{0}b".into() });
    assert!(Run::try_from(run).is_err());
    let roots = vec![
        pb::EnvPath { wsl_distro: String::new(), path: "/srv".into() };
        console_domain::limits::MAX_WORKSPACE_ROOTS + 1
    ];
    let ws = pb::Workspace {
        id: WorkspaceId::new().to_bytes().to_vec(),
        name: "w".into(),
        roots,
        ..Default::default()
    };
    assert!(Workspace::try_from(ws).is_err(), "roots are bounded");
}

#[test]
fn screen_updates_are_validated_when_decoded() {
    // Spec §12.2: titles at most 1,024 characters; rows and the cursor within the screen.
    let base = ScreenUpdate {
        run: RunId::new(),
        reset: true,
        size: size(),
        alternate: false,
        cursor: Cursor::default(),
        modes: ScreenModes::default(),
        title: None,
        cwd: None,
        rows: Vec::new(),
        more: false,
    };
    let wire = |update: &ScreenUpdate| pb::ScreenUpdate::from(update);
    // A receiver refuses what a careless sender put on the wire...
    let titled = |title: String| pb::ScreenUpdate { title: Some(title), ..wire(&base) };
    assert!(ScreenUpdate::try_from(titled("t".repeat(1025))).is_err());
    assert!(ScreenUpdate::try_from(titled("a\u{7}b".into())).is_err());
    let bad_cwd = pb::ScreenUpdate {
        cwd: Some(pb::EnvPath { wsl_distro: String::new(), path: "a\nb".into() }),
        ..wire(&base)
    };
    assert!(ScreenUpdate::try_from(bad_cwd).is_err());
    // ...while the encoder sanitizes the program's title and drops its invalid path, so what a
    // producer sends always decodes.
    let long_title = ScreenUpdate {
        title: Some("t".repeat(1025)),
        cwd: Some(EnvPath::Host(PathBuf::from("a\nb"))),
        ..base.clone()
    };
    let sent = ScreenUpdate::try_from(wire(&long_title)).unwrap();
    assert_eq!(sent.title.map(|t| t.chars().count()), Some(1024));
    assert_eq!(sent.cwd, None);
    let far_row = ScreenUpdate { rows: vec![(40, ScreenRow::default())], ..base.clone() };
    assert!(ScreenUpdate::try_from(wire(&far_row)).is_err());
    let far_cursor =
        ScreenUpdate { cursor: Cursor { col: 120, ..Cursor::default() }, ..base.clone() };
    assert!(ScreenUpdate::try_from(wire(&far_cursor)).is_err());
    assert_eq!(ScreenUpdate::try_from(wire(&base)), Ok(base));
}

#[test]
fn line_segments_join_into_their_logical_line() {
    // A logical line longer than 16 KiB travels as segments; line indexes count segments and a
    // client joins segments with `continues` for wrapping, copy, and search.
    let limit = console_domain::limits::MAX_TEXT_BYTES;
    let logical = "ab".repeat(limit + limit / 2);
    let chunks: Vec<&str> =
        logical.as_bytes().chunks(limit).map(|c| std::str::from_utf8(c).unwrap()).collect();
    assert_eq!(chunks.len(), 3);
    let wire: Vec<pb::Line> = chunks
        .iter()
        .enumerate()
        .map(|(i, text)| {
            let line =
                LogicalLine::segment(StyledText::plain(*text).unwrap(), 0, i + 1 < chunks.len());
            pb::Line::from(&line)
        })
        .collect();
    let mut joined = Vec::new();
    let mut current = String::new();
    for line in wire {
        let line =
            LogicalLine::try_from(pb::Line::decode(line.encode_to_vec().as_slice()).unwrap())
                .unwrap();
        current.push_str(line.text.text());
        if !line.continues {
            joined.push(std::mem::take(&mut current));
        }
    }
    assert_eq!(joined, vec![logical]);
}

#[test]
fn the_largest_records_fit_one_frame() {
    // Spec §7.2: every message fits one frame. Each record type at its bounds, in the message
    // that carries it, stays below 1 MiB.
    use console_domain::limits::{
        MAX_CELL_TEXT_BYTES, MAX_COMPLETION_DESCRIPTION_BYTES, MAX_COMPLETION_ITEMS,
        MAX_COMPLETION_TEXT_BYTES, MAX_LAUNCH_BYTES, MAX_PANES_PER_VIEW, MAX_PATH_BYTES,
        MAX_RUNS_PER_CELL, MAX_TITLE_CHARS, MAX_VIEWS_PER_WORKSPACE, MAX_WORKSPACE_ROOTS,
    };
    let frame = |len: usize| assert!(len + 64 < MAX_FRAME_LEN, "{len} bytes");
    let name = "é".repeat(MAX_TITLE_CHARS);
    let path = |n| EnvPath::Host(PathBuf::from("p".repeat(n)));

    let mut ws = Workspace::new(
        WorkspaceId::new(),
        name.clone(),
        vec![path(MAX_PATH_BYTES); MAX_WORKSPACE_ROOTS],
    )
    .unwrap();
    for _ in 0..MAX_VIEWS_PER_WORKSPACE {
        ws.add_view(ViewId::new()).unwrap();
    }
    frame(pb::Workspace::try_from(&ws).unwrap().encoded_len());

    // Views carry no drafts: the largest view is far below a frame (about 25 KiB).
    let share = 1.0 / MAX_PANES_PER_VIEW as f32;
    let row = (0..MAX_PANES_PER_VIEW)
        .map(|_| {
            let pane = Pane {
                scroll: Some(ScrollAnchor { cell: CellId::new(), line: u64::MAX }),
                follow: false,
                ..Pane::new(SurfaceId::new())
            };
            (share, LayoutNode::single(pane))
        })
        .collect();
    let layout =
        LayoutNode::Split { axis: console_domain::workspace::Axis::Horizontal, children: row };
    let view = View::new(ViewId::new(), ws.id, name.clone(), Some(layout)).unwrap();
    let view_len = pb::View::from(&view).encoded_len();
    frame(view_len);
    assert!(view_len < crate::common::STREAM_TARGET_LEN, "{view_len} bytes");
    // A pane's draft is its own record, as large as a command, in its own message.
    let draft = "d".repeat(MAX_CELL_TEXT_BYTES);
    frame(crate::client::pb::PaneDraft { draft: draft.clone() }.encoded_len());
    let save = crate::client::pb::SetPaneState {
        view: view.id.to_bytes().to_vec(),
        pane: PaneId::new().to_bytes().to_vec(),
        scroll: Some(pb::ScrollAnchor { cell: CellId::new().to_bytes().to_vec(), line: u64::MAX }),
        follow: true,
        draft: Some(draft),
    };
    frame(save.encoded_len());

    let mut launch = launch();
    launch.env = ExecEnv::Host;
    launch.cwd = None;
    launch.args = vec!["a".repeat(MAX_LAUNCH_BYTES - launch.program.len() - 9)];
    launch.env_overrides = vec![("N".into(), "v".into())];
    let info = KernelSessionInfo {
        id: KernelSessionId::new(),
        surface: SurfaceId::new(),
        launch: launch.clone(),
        level: KernelLevel::Full,
        state: KernelState::Ended(KernelExit::Code(1)),
        size: size(),
        cwd: Some(path(MAX_PATH_BYTES)),
        fallback_run: Some(RunId::new()),
        wsl: None,
    };
    frame(pb::KernelSessionInfo::try_from(&info).unwrap().encoded_len());
    frame(
        pb::Profile::try_from(&Profile { id: ProfileId::new(), name: name.clone(), launch })
            .unwrap()
            .encoded_len(),
    );

    let cell = Cell {
        id: CellId::new(),
        kind: CellKind::Command(CommandCell {
            text: "t".repeat(MAX_CELL_TEXT_BYTES),
            draft: Some("d".repeat(MAX_CELL_TEXT_BYTES)),
            runs: (0..MAX_RUNS_PER_CELL).map(|_| RunId::new()).collect(),
            imported: false,
        }),
        revision: u64::MAX,
    };
    frame(pb::Cell::from(&cell).encoded_len());
    let run = Run {
        submitted_text: "t".repeat(MAX_CELL_TEXT_BYTES),
        cwd_before: Some(path(MAX_PATH_BYTES)),
        cwd_after: Some(path(MAX_PATH_BYTES)),
        ..finished_run(RunStatus::Failed(i32::MIN))
    };
    frame(pb::Run::try_from(&run).unwrap().encoded_len());

    // The largest line segment: all text, a style run per byte, and every link at its limit.
    let text = "x".repeat(console_domain::limits::MAX_TEXT_BYTES);
    let busy = Style {
        fg: Color::Rgb(255, 255, 255),
        bg: Color::Rgb(1, 1, 1),
        underline_color: Color::Rgb(2, 2, 2),
        underline: Underline::Dashed,
        flags: StyleFlags::from_bits(255),
    };
    let styles = vec![StyleRun { len: 1, style: busy }; text.len()];
    let links = (0..console_domain::limits::MAX_LINKS_PER_LINE as u32)
        .map(|i| Link {
            start: i,
            len: 1,
            uri: "u".repeat(console_domain::limits::MAX_LINK_URI_BYTES),
        })
        .collect();
    let line = LogicalLine::segment(StyledText::new(text, styles, links).unwrap(), u32::MAX, true);
    frame(pb::Line::from(&line).encoded_len());

    // A run with every 2.1 field at its bound.
    let run = Run { type_ahead_discarded: u64::MAX, ..run };
    frame(pb::Run::try_from(&run).unwrap().encoded_len());

    // The largest completion item, alone in a reply and as many as fit the items budget.
    let item = CompletionItem {
        text: "t".repeat(MAX_COMPLETION_TEXT_BYTES),
        replace_before: u32::MAX,
        replace_after: u32::MAX,
        display: Some("d".repeat(MAX_COMPLETION_TEXT_BYTES)),
        description: Some("s".repeat(MAX_COMPLETION_DESCRIPTION_BYTES)),
        kind: Some(CompletionKind::CommandLine),
        source: CompletionSource::History,
    };
    let item_len = pb::CompletionItem::from(&item).encoded_len();
    frame(item_len);
    let (items, cut) = completion_items_to_wire(&vec![item; MAX_COMPLETION_ITEMS]);
    assert!(cut, "a reply of the largest items is cut");
    let reply = crate::client::pb::Completions {
        items,
        truncated: true,
        kernel: pb::KernelCompletion::Answered as i32,
    };
    let reply = crate::client::pb::ServerMessage {
        request_id: u64::MAX,
        body: Some(crate::client::pb::server_message::Body::Completions(reply)),
    };
    frame(reply.encoded_len());
    // Small items are cut by count, not by size.
    let small = CompletionItem { text: "ls".into(), display: None, description: None, ..item_of() };
    let (items, cut) = completion_items_to_wire(&vec![small; MAX_COMPLETION_ITEMS + 1]);
    assert_eq!((items.len(), cut), (MAX_COMPLETION_ITEMS, true));

    // The largest history entry: a command and a working directory at their bounds.
    let entry = HistoryEntry {
        run: RunId::new(),
        text: "t".repeat(MAX_CELL_TEXT_BYTES),
        surface: SurfaceId::new(),
        workspace: Some(WorkspaceId::new()),
        cwd: Some(path(MAX_PATH_BYTES)),
        started_at: Some(Timestamp(u64::MAX)),
        status: RunStatus::Failed(i32::MIN),
    };
    frame(pb::HistoryEntry::try_from(&entry).unwrap().encoded_len());
}

fn item_of() -> CompletionItem {
    CompletionItem {
        text: "Get-ChildItem".into(),
        replace_before: 7,
        replace_after: 0,
        display: Some("Get-ChildItem".into()),
        description: Some("Get-ChildItem [[-Path] <string[]>]".into()),
        kind: Some(CompletionKind::Command),
        source: CompletionSource::Kernel,
    }
}

#[test]
fn completion_items_and_history_entries_round_trip() {
    let through = |item: &CompletionItem| {
        let wire = pb::CompletionItem::from(item);
        CompletionItem::try_from(
            pb::CompletionItem::decode(wire.encode_to_vec().as_slice()).unwrap(),
        )
    };
    let plain = CompletionItem { display: None, description: None, kind: None, ..item_of() };
    let wire = pb::CompletionItem::from(&plain);
    assert_eq!(wire.kind, pb::CompletionKind::Unspecified as i32, "no kind is UNSPECIFIED");
    assert_eq!(through(&plain), Ok(plain));
    for source in [CompletionSource::Kernel, CompletionSource::History, CompletionSource::Path] {
        for kind in
            [CompletionKind::Command, CompletionKind::Directory, CompletionKind::CommandLine]
        {
            let item = CompletionItem { source, kind: Some(kind), ..item_of() };
            assert_eq!(through(&item), Ok(item));
        }
    }
    // Untrusted text for display is checked on decode; unknown values are refused.
    let wire = pb::CompletionItem::from(&item_of());
    let control = pb::CompletionItem { text: "a\u{1b}[2J".into(), ..wire.clone() };
    assert!(matches!(CompletionItem::try_from(control), Err(ConvertError::Invalid { .. })));
    let no_source = pb::CompletionItem { source: 0, ..wire.clone() };
    assert_eq!(CompletionItem::try_from(no_source), Err(ConvertError::UnknownEnum("source")));
    // A kind of a later minor reads as no kind: the item stays usable.
    let odd_kind = pb::CompletionItem { kind: 99, ..wire };
    assert_eq!(CompletionItem::try_from(odd_kind), Ok(CompletionItem { kind: None, ..item_of() }));

    let entry = HistoryEntry {
        run: RunId::new(),
        text: "cargo test -p console-domain".into(),
        surface: SurfaceId::new(),
        workspace: Some(WorkspaceId::new()),
        cwd: Some(EnvPath::Wsl { distro: "Ubuntu".into(), path: "/home/u/src".into() }),
        started_at: Some(Timestamp(1_700_000_000_000)),
        status: RunStatus::Failed(101),
    };
    assert_eq!(round_trip::<HistoryEntry, pb::HistoryEntry>(&entry), entry);
    let queued = HistoryEntry {
        workspace: None,
        cwd: None,
        started_at: None,
        status: RunStatus::Queued,
        ..entry.clone()
    };
    assert_eq!(round_trip::<HistoryEntry, pb::HistoryEntry>(&queued), queued);
    let mut wire = pb::HistoryEntry::try_from(&entry).unwrap();
    wire.started_at_ms = None;
    assert!(matches!(HistoryEntry::try_from(wire), Err(ConvertError::Invalid { .. })));
}

// ---------------------------------------------------------------------------------------------
// Handshake and errors
// ---------------------------------------------------------------------------------------------

const fn v(major: u32, minor: u32) -> ProtocolVersion {
    ProtocolVersion::new(major, minor)
}

#[test]
fn a_handshake_negotiates_and_carries_the_daemon_instance_id() {
    // Spec §7.2: major.minor, client kind, version, capabilities; daemon version, channel, and
    // a random daemon instance ID.
    let offer = hello(ClientKind::Gui, "0.1.0", &[v(2, 3)], &["future.feature"]);
    let accepted = accept_hello(&offer, &[v(2, 1)], &[ClientKind::Gui, ClientKind::Cli]).unwrap();
    assert_eq!(accepted.negotiated, v(2, 1), "same major: the lower minor");
    assert_eq!(accepted.client_kind, ClientKind::Gui);
    let instance = DaemonInstanceId::new();
    assert_ne!(DaemonInstanceId::new(), instance, "random per daemon process");
    let ack = hello_ack(&accepted, "0.2.0", &[], &Channel::dev(), instance);
    let checked = check_ack(&ack, &[v(2, 3)]).unwrap();
    assert_eq!(checked.negotiated, v(2, 1));
    assert_eq!(checked.instance, instance);
    assert_eq!(checked.channel, Channel::dev());
    assert_eq!(checked.daemon_version, "0.2.0");
}

#[test]
fn different_majors_are_incompatible_and_the_refusal_says_what_the_daemon_speaks() {
    let offer = hello(ClientKind::Cli, "9.0.0", &[v(9, 0)], &[]);
    let err = accept_hello(&offer, &[v(2, 0)], &[ClientKind::Cli]).unwrap_err();
    assert!(matches!(err, HandshakeError::Incompatible(_)));
    let refused = refusal(&err, &[v(2, 0)], "0.2.0");
    assert_eq!(refused.code, ErrorCode::IncompatibleVersion);
    let wire = pb::Error::from(refused.clone());
    let back = RemoteError::from(pb::Error::decode(wire.encode_to_vec().as_slice()).unwrap());
    assert_eq!(back, refused);
    assert_eq!(back.daemon.unwrap().supported, vec![v(2, 0)]);
}

#[test]
fn a_kind_the_endpoint_does_not_serve_is_refused() {
    // A session host may not speak the client protocol, and a GUI not the host protocol.
    let offer = hello(ClientKind::Host, "0.1.0", &[v(1, 0)], &[]);
    let err = accept_hello(&offer, &[v(1, 0)], &[ClientKind::Gui]).unwrap_err();
    assert_eq!(err, HandshakeError::KindNotAccepted(pb::ClientKind::Host as i32));
    assert_eq!(refusal(&err, &[v(1, 0)], "x").code, ErrorCode::PermissionDenied);
    let mut unknown = hello(ClientKind::Gui, "0.1.0", &[v(1, 0)], &[]);
    unknown.client_kind = 99;
    assert!(accept_hello(&unknown, &[v(1, 0)], &[ClientKind::Gui]).is_err());
}

#[test]
fn handshake_limits_and_bad_acknowledgements_are_refused() {
    let many = vec!["c"; MAX_HANDSHAKE_LIST_LEN + 1];
    let offer = hello(ClientKind::Gui, "0.1.0", &[v(2, 0)], &many);
    assert_eq!(
        accept_hello(&offer, &[v(2, 0)], &[ClientKind::Gui]),
        Err(HandshakeError::FieldTooLarge("capabilities"))
    );

    let accepted = accept_hello(
        &hello(ClientKind::Gui, "0.1.0", &[v(2, 0)], &[]),
        &[v(2, 0)],
        &[ClientKind::Gui],
    )
    .unwrap();
    let good = hello_ack(&accepted, "0.1.0", &[], &Channel::stable(), DaemonInstanceId::new());
    let mut ack = good.clone();
    ack.daemon_instance_id.clear();
    assert_eq!(
        check_ack(&ack, &[v(2, 0)]),
        Err(HandshakeError::BadInstanceId(0)),
        "the instance id is required"
    );
    let mut ack = good.clone();
    ack.channel = "Not A Channel".into();
    assert!(matches!(check_ack(&ack, &[v(2, 0)]), Err(HandshakeError::BadChannel(_))));
    assert_eq!(check_ack(&good, &[v(3, 0)]), Err(HandshakeError::UnofferedVersion(v(2, 0))));
    let mut ack = good;
    ack.negotiated = None;
    assert_eq!(check_ack(&ack, &[v(2, 0)]), Err(HandshakeError::MissingVersion));
}

#[test]
fn the_handshake_frame_layout_matches_the_earlier_protocol() {
    // Either side of a mismatch with the `console.v1` protocol can read the other's first frame
    // and report INCOMPATIBLE_VERSION (common.proto header).
    let new_hello = crate::client::pb::ClientMessage {
        request_id: 1,
        operation_id: Vec::new(),
        body: Some(crate::client::pb::client_message::Body::Hello(hello(
            ClientKind::Gui,
            "0.2.0",
            &[v(2, 0)],
            &[],
        ))),
    };
    let old = crate::pb::ClientFrame::decode(new_hello.encode_to_vec().as_slice()).unwrap();
    let Some(crate::pb::client_frame::Body::Hello(old_hello)) = old.body else {
        panic!("not read as a hello")
    };
    assert_eq!(old_hello.supported, vec![crate::pb::ProtocolVersion { major: 2, minor: 0 }]);

    let old_refusal = crate::pb::ServerFrame {
        request_id: 1,
        body: Some(crate::pb::server_frame::Body::Error(
            crate::error::RemoteError::incompatible_version("no common major", &[v(1, 0)], "0.1.0")
                .into(),
        )),
    };
    let new =
        crate::client::pb::ServerMessage::decode(old_refusal.encode_to_vec().as_slice()).unwrap();
    let Some(crate::client::pb::server_message::Body::Error(error)) = new.body else {
        panic!("not read as an error")
    };
    let error = RemoteError::from(error);
    assert_eq!(error.code, ErrorCode::IncompatibleVersion);
    assert_eq!(error.daemon.unwrap().supported, vec![v(1, 0)]);
}

#[test]
fn errors_round_trip_and_unknown_codes_are_internal() {
    for code in [
        ErrorCode::StaleRevision,
        ErrorCode::NotFound,
        ErrorCode::PermissionDenied,
        ErrorCode::QuotaExceeded,
        ErrorCode::Unsupported,
        ErrorCode::IncompatibleVersion,
        ErrorCode::Busy,
        ErrorCode::Internal,
    ] {
        let error = RemoteError::new(code, "detail");
        assert_eq!(RemoteError::from(pb::Error::from(error.clone())), error);
    }
    let future = pb::Error { code: 4242, message: "new".into(), ..Default::default() };
    assert_eq!(RemoteError::from(future).code, ErrorCode::Internal);
    // The numbers are part of the wire contract.
    assert_eq!(pb::ErrorCode::StaleRevision as i32, 1);
    assert_eq!(pb::ErrorCode::IncompatibleVersion as i32, 8);
    assert_eq!(pb::ErrorCode::Busy as i32, 9);

    // Since 2.3, a reason: it round-trips; none is UNSPECIFIED on the wire (what an earlier
    // sender sends), and an unknown one reads as none.
    let open = RemoteError::new(ErrorCode::Busy, "paste").with_reason(ErrorReason::PasteOpen);
    let wire = pb::Error::from(open.clone());
    assert_eq!(wire.reason, 1);
    assert_eq!(RemoteError::from(wire), open);
    assert_eq!(pb::Error::from(RemoteError::new(ErrorCode::Busy, "x")).reason, 0);
    let future = pb::Error { code: 9, reason: 77, ..Default::default() };
    assert_eq!(RemoteError::from(future).reason, None);
}

#[test]
fn domain_failures_map_to_the_spec_error_codes() {
    use console_domain::document::DocumentError;
    use console_domain::kernel::KernelError;
    use console_domain::workspace::EditError;
    use console_domain::workspace::lifecycle::LifecycleError;
    let k = KernelSessionId::new();
    let cases: Vec<(RemoteError, ErrorCode)> = vec![
        (DocumentError::StaleRevision { expected: 1, actual: 2 }.into(), ErrorCode::StaleRevision),
        (DocumentError::CellNotFound(CellId::new()).into(), ErrorCode::NotFound),
        (
            DocumentError::WrongRunStatus { run: RunId::new(), status: RunStatus::Running }.into(),
            ErrorCode::Busy,
        ),
        (DocumentError::FinishedRun(RunId::new()).into(), ErrorCode::Busy),
        (KernelError::WrongState(KernelState::Starting).into(), ErrorCode::Busy),
        (KernelError::InvalidSize.into(), ErrorCode::Unsupported),
        (EditError::StaleRevision { expected: 1, actual: 2 }.into(), ErrorCode::StaleRevision),
        (
            EditError::Layout(console_domain::workspace::LayoutError::PaneNotFound(PaneId::new()))
                .into(),
            ErrorCode::NotFound,
        ),
        (LifecycleError::NotEndable(k).into(), ErrorCode::PermissionDenied),
        (LifecycleError::KernelLive(k).into(), ErrorCode::Busy),
        (ConvertError::Missing("run").into(), ErrorCode::Unsupported),
        (console_domain::input::PasteRefusal::PasteOpen.into(), ErrorCode::Busy),
        (console_domain::input::PasteRefusal::OutOfOrder.into(), ErrorCode::Unsupported),
        (EditError::Limit("bytes in the draft").into(), ErrorCode::QuotaExceeded),
        (DocumentError::TooManyRuns(CellId::new()).into(), ErrorCode::QuotaExceeded),
    ];
    for (error, code) in cases {
        assert_eq!(error.code, code, "{error}");
    }
}

// ---------------------------------------------------------------------------------------------
// Frame limits (spec §7.2)
// ---------------------------------------------------------------------------------------------

#[test]
fn frames_are_limited_to_one_mebibyte() {
    let codec = codec();
    assert_eq!(codec.max_frame_len(), MAX_FRAME_LEN);
    assert_eq!(MAX_FRAME_LEN, 1 << 20);

    // Oversized on encode: refused, nothing written.
    let huge = pb::Line { text: "x".repeat(MAX_FRAME_LEN), ..Default::default() };
    let mut buf = BytesMut::new();
    assert!(matches!(codec.encode(&huge, &mut buf), Err(FrameError::TooLarge { .. })));
    assert!(buf.is_empty());

    // Oversized on decode: refused from the header alone.
    let mut buf = BytesMut::new();
    buf.put_u32(u32::try_from(MAX_FRAME_LEN + 1).unwrap());
    assert!(matches!(codec.decode::<pb::Line>(&mut buf), Err(FrameError::TooLarge { .. })));

    // Truncated: waits for more bytes, then decodes.
    let line = pb::Line { text: "hello".into(), cells: 5, ..Default::default() };
    let mut full = BytesMut::new();
    codec.encode(&line, &mut full).unwrap();
    let mut partial = BytesMut::from(&full[..full.len() - 1]);
    assert_eq!(codec.decode::<pb::Line>(&mut partial), Ok(None));
    partial.extend_from_slice(&full[full.len() - 1..]);
    assert_eq!(codec.decode::<pb::Line>(&mut partial), Ok(Some(line)));

    // Zero-length: a valid frame holding the empty message.
    let mut zero = BytesMut::from(&[0u8, 0, 0, 0][..]);
    assert_eq!(codec.decode::<pb::Line>(&mut zero), Ok(Some(pb::Line::default())));
    assert!(zero.is_empty());

    // Garbage payload: a decode error, not a panic.
    let mut garbage = BytesMut::from(&[0u8, 0, 0, 2, 0x12, 0x7F][..]);
    assert!(matches!(codec.decode::<pb::Line>(&mut garbage), Err(FrameError::Decode(_))));
}

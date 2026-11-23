//! The window set, the size claim, and the typing indicator without a window (spec §4.6, §7.6,
//! §10.4, F-032).

use console_domain::ids::{DocumentId, ProfileId, SurfaceId};
use console_domain::input::{
    Key, KeyAction, KeyEvent, Modifiers, MouseAction, MouseButton, MouseEvent, PastePart,
};
use console_domain::workspace::{LayoutNode, Pane, Surface, View, Workspace};

use super::*;

fn selection(active: Option<ViewId>) -> Selection {
    Selection { active, ..Selection::default() }
}

fn window(active: Option<ViewId>, x: f32) -> SavedWindow {
    SavedWindow {
        selection: selection(active),
        bounds: Some(SavedBounds {
            x,
            y: 40.,
            width: 900.,
            height: 600.,
            state: WindowState::Windowed,
        }),
    }
}

/// A window closed while others stay open leaves the set; the last one closed stays, and so do
/// all of them when the application quits (spec §10.4: the window set comes back).
#[test]
fn closing_a_window_drops_it_unless_it_is_the_last_or_the_application_quits() {
    let mut set = WindowSet::new();
    let a = set.opened(window(None, 0.));
    let b = set.opened(window(None, 100.));
    let c = set.opened(window(None, 200.));
    assert_eq!(set.open_keys(), [a, b, c]);
    set.closed(b);
    assert_eq!(set.saved(), [window(None, 0.), window(None, 200.)], "the user closed it");
    set.closed(a);
    set.closed(c);
    assert_eq!(set.saved(), [window(None, 200.)], "the last window is kept");
    assert_eq!(set.open_count(), 0);

    // A new start: what the last one kept is replaced by the windows that open now.
    let d = set.opened(window(None, 300.));
    let e = set.opened(window(None, 400.));
    assert_eq!(set.open_keys(), [d, e]);
    set.quit();
    set.closed(d);
    set.closed(e);
    assert_eq!(set.saved(), [window(None, 300.), window(None, 400.)], "a quit keeps them all");
}

#[test]
fn a_window_updates_only_its_own_entry_and_the_last_active_follows_the_open_ones() {
    let mut set = WindowSet::new();
    let a = set.opened(SavedWindow::default());
    let b = set.opened(SavedWindow::default());
    assert_eq!(set.last_active(), Some(a), "the first window, until another is activated");
    let view = ViewId::new();
    set.update(b, |saved| saved.selection.active = Some(view));
    assert_eq!(set.get(b).and_then(|w| w.selection.active), Some(view));
    assert_eq!(set.get(a).and_then(|w| w.selection.active), None);
    set.activated(b);
    assert_eq!(set.last_active(), Some(b));
    set.closed(b);
    assert_eq!(set.last_active(), Some(a), "the active one closed: another open one");
    assert!(!set.is_open(b));
    set.activated(b);
    assert_eq!(set.last_active(), Some(a), "a closed window is never the active one");
}

#[test]
fn at_most_max_windows_are_open() {
    let mut set = WindowSet::new();
    for _ in 0..MAX_WINDOWS {
        assert!(set.can_open());
        set.opened(SavedWindow::default());
    }
    assert!(!set.can_open());
}

/// The workbench of one workspace with views `names`; their ids.
fn state(names: &[&str]) -> (WorkbenchState, Vec<ViewId>) {
    let surface =
        Surface::new(SurfaceId::new(), "S".to_owned(), DocumentId::new(), ProfileId::new())
            .unwrap();
    let mut workspace = Workspace::new(WorkspaceId::new(), "W".to_owned(), Vec::new()).unwrap();
    let views: Vec<View> = names
        .iter()
        .map(|name| {
            let layout = Some(LayoutNode::single(Pane::new(surface.id)));
            View::new(ViewId::new(), workspace.id, (*name).to_owned(), layout).unwrap()
        })
        .collect();
    workspace.views = views.iter().map(|view| view.id).collect();
    let ids = workspace.views.clone();
    let state = WorkbenchState {
        workspaces: vec![workspace],
        views,
        surfaces: vec![surface],
        profiles: Vec::new(),
    };
    (state, ids)
}

/// Spec §10.4: the windows come back, dropping those whose view no longer exists or is closed;
/// at least one window always opens.
#[test]
fn the_windows_to_restore_are_those_whose_view_still_exists() {
    let (mut state, views) = state(&["Main", "Tests", "Closed"]);
    state.views[2].archived_at = Some(Timestamp(5));
    let gone = ViewId::new();
    let saved = vec![
        window(Some(views[0]), 0.),
        window(Some(gone), 100.),
        window(Some(views[1]), 200.),
        window(Some(views[2]), 300.),
        window(None, 400.),
    ];
    let restored = to_restore(&state, saved);
    assert_eq!(
        restored,
        [window(Some(views[0]), 0.), window(Some(views[1]), 200.), window(None, 400.)]
    );

    let restored = to_restore(&state, vec![window(Some(gone), 50.)]);
    assert_eq!(restored, [SavedWindow { selection: Selection::default(), ..window(None, 50.) }]);
    assert_eq!(to_restore(&state, Vec::new()), [SavedWindow::default()], "a first start");
    let many = vec![window(Some(views[0]), 0.); MAX_WINDOWS + 3];
    assert_eq!(to_restore(&state, many).len(), MAX_WINDOWS, "bounded");
}

/// The windows' text is read back as written; what is not understood is skipped, a cache of a
/// single window without bounds is read as one window, and the count is bounded.
#[test]
fn the_windows_text_round_trips_and_anything_else_is_skipped() {
    let (_, views) = state(&["Main", "Tests"]);
    let pane = PaneId::new();
    let workspace = WorkspaceId::new();
    let mut first = window(Some(views[0]), -1200.5);
    first.selection.focused.insert(views[0], pane);
    first.selection.maximized.insert(views[0], pane);
    first.selection.collapsed.insert(workspace);
    let mut second = window(Some(views[1]), 30.);
    second.bounds = Some(SavedBounds { state: WindowState::Maximized, ..second.bounds.unwrap() });
    let third = SavedWindow { selection: selection(None), bounds: None };
    let windows = vec![first, second, third];
    assert_eq!(parse_windows(&windows_text(&windows)), windows);

    // A cache of one window, before windows had bounds.
    let old = format!("active {}\nfocus {} {pane}\n", views[0], views[0]);
    let read = parse_windows(&old);
    assert_eq!(read.len(), 1);
    assert_eq!(read[0].selection.active, Some(views[0]));
    assert_eq!(read[0].bounds, None);

    // Nonsense: skipped, never a panic.
    for line in [
        "window nan 0 900 600 windowed",
        "window 0 0 1 1 windowed",
        "window 0 0 900 600 sideways",
        "window 0 0 9e9 600 windowed",
        "window 1 2 3",
    ] {
        let read = parse_windows(line);
        assert_eq!(read, [SavedWindow::default()], "{line}");
    }
    assert_eq!(parse_windows("active nonsense\nfocus a b\n\u{0}"), [SavedWindow::default()]);
    assert!(parse_windows("").is_empty());
    let many = "window -\n".repeat(MAX_WINDOWS * 4);
    assert_eq!(parse_windows(&many).len(), MAX_WINDOWS, "bounded");
}

fn key() -> InputEvent {
    InputEvent::Text("x".to_owned())
}

/// Spec §7.6: the focus alone claims nothing; the first keystroke after it claims, the ones
/// after it do not; a mouse event or a focus report neither claims nor uses up the claim.
#[test]
fn the_size_authority_is_claimed_on_the_first_keystroke_after_the_focus() {
    let mut claim = SizeClaim::default();
    assert!(!claim.claims(&key()), "no focus came: the daemon's own rule applies");
    claim.focused();
    assert!(!claim.claims(&InputEvent::Focus(true)));
    let click = MouseEvent {
        action: MouseAction::Press,
        button: Some(MouseButton::Left),
        col: 1,
        row: 1,
        modifiers: Modifiers::empty(),
    };
    assert!(!claim.claims(&InputEvent::Mouse(click)));
    assert!(claim.claims(&key()), "the first keystroke after the focus");
    assert!(!claim.claims(&key()), "once");
    claim.focused();
    let paste = PastePart { text: "p".to_owned(), first: true, last: true };
    assert!(claim.claims(&InputEvent::Paste(paste)));
    claim.focused();
    let press = KeyEvent {
        key: Key::Char('a'),
        action: KeyAction::Press,
        modifiers: Modifiers::empty(),
        text: "a".to_owned(),
        physical: None,
        shifted: None,
        windows_vk: None,
    };
    // A release is no typing: a window losing the focus releases the keys still held.
    let release = KeyEvent { action: KeyAction::Release, text: String::new(), ..press.clone() };
    assert!(!is_typing(&InputEvent::Key(release.clone())));
    assert!(!claim.claims(&InputEvent::Key(release)), "a release claims nothing");
    assert!(claim.claims(&InputEvent::Key(press.clone())), "and leaves the claim armed");
    let repeat = KeyEvent { action: KeyAction::Repeat, ..press };
    assert!(is_typing(&InputEvent::Key(repeat)));
}

/// Spec §4.6: the indicator shows while another client's input is under 10 s old, goes when
/// this window types or the daemon says it typed, and is announced once each time it appears.
#[test]
fn the_typing_indicator_shows_for_ten_seconds_after_another_window_typed() {
    let mut typing = Typing::default();
    let at = Timestamp(100_000);
    assert!(!typing.shown(at));
    typing.reported(LastInput { at, here: false });
    assert!(typing.shown(Timestamp(100_001)));
    assert!(typing.shown(Timestamp(109_999)));
    assert!(!typing.shown(Timestamp(110_000)), "10 s later");
    assert_eq!(typing.hides_in(Timestamp(104_000)), Some(std::time::Duration::from_secs(6)));
    assert_eq!(typing.hides_in(Timestamp(110_000)), None);

    // Announced once while it shows; again after it went and came back.
    assert!(typing.announce(Timestamp(100_010)));
    assert!(!typing.announce(Timestamp(100_020)));
    typing.reported(LastInput { at: Timestamp(101_000), here: false });
    assert!(!typing.announce(Timestamp(101_010)), "still the same appearance");
    assert!(!typing.announce(Timestamp(120_000)), "gone");
    typing.reported(LastInput { at: Timestamp(130_000), here: false });
    assert!(typing.announce(Timestamp(130_010)), "it came back");

    // This window typed: gone at once; the daemon says so too.
    typing.typed_here();
    assert!(!typing.shown(Timestamp(130_020)));
    typing.reported(LastInput { at: Timestamp(131_000), here: false });
    typing.reported(LastInput { at: Timestamp(131_500), here: true });
    assert!(!typing.shown(Timestamp(131_600)));
    typing.reported(LastInput { at: Timestamp(132_000), here: false });
    typing.reset();
    assert_eq!(typing, Typing::default());
}

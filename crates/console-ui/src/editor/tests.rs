//! The input editor on GPUI's headless test platform: keys go through GPUI's dispatch and key
//! bindings, typed text through the input handler the editor registers. No OS window.

use std::cell::RefCell;
use std::rc::Rc;

use console_domain::completion::{CompletionKind, CompletionSource, KernelCompletion};
use console_domain::history::{HistoryEntry, TextMatch};
use console_domain::ids::{RunId, SurfaceId};
use console_domain::run::RunStatus;
use console_domain::time::Timestamp;
use gpui::{Entity, EntityInputHandler, Focusable, TestAppContext, VisualTestContext};

use super::*;

/// The request's search text, if it searches.
fn searched(request: &HistoryRequest) -> Option<&str> {
    request.text.as_ref().map(|filter| {
        assert_eq!((filter.mode, filter.ignore_case), (TextMatch::Substring, true));
        filter.text.as_str()
    })
}

type Events = Rc<RefCell<Vec<EditorEvent>>>;

struct Fixture<'a> {
    editor: Entity<InputEditor>,
    events: Events,
    cx: &'a mut VisualTestContext,
}

fn open(cx: &mut TestAppContext) -> Fixture<'_> {
    cx.update(init);
    let (editor, cx) = cx.add_window_view(|_, cx| InputEditor::new(cx));
    let events = Events::default();
    let sink = events.clone();
    cx.update(|window, cx| {
        cx.subscribe(&editor, move |_, event: &EditorEvent, _| {
            sink.borrow_mut().push(event.clone())
        })
        .detach();
        window.focus(&editor.focus_handle(cx), cx);
    });
    let mut fixture = Fixture { editor, events, cx };
    fixture.draw();
    fixture
}

impl Fixture<'_> {
    fn draw(&mut self) {
        self.cx.update(|window, cx| window.draw(cx).clear(cx));
        self.cx.run_until_parked();
    }

    fn keys(&mut self, keys: &str) {
        self.cx.simulate_keystrokes(keys);
        self.draw();
    }

    /// Text through the input handler, as the platform delivers a typed character or an input
    /// method's commit.
    fn type_text(&mut self, text: &str) {
        self.editor.update_in(self.cx, |editor, window, cx| {
            editor.replace_text_in_range(None, text, window, cx);
        });
        self.draw();
    }

    fn text(&mut self) -> String {
        self.editor.read_with(self.cx, |editor, _| editor.text().to_owned())
    }

    fn take_events(&mut self) -> Vec<EditorEvent> {
        self.events
            .borrow_mut()
            .drain(..)
            .filter(|event| *event != EditorEvent::DraftChanged)
            .collect()
    }

    fn history_request(&mut self) -> HistoryRequest {
        let requests: Vec<HistoryRequest> = self
            .take_events()
            .into_iter()
            .filter_map(|event| match event {
                EditorEvent::HistoryRequested(request) => Some(request),
                _ => None,
            })
            .collect();
        requests.last().cloned().expect("a history request")
    }

    fn supply_history(&mut self, id: u64, entries: &[&str]) {
        let page = HistoryPage {
            entries: entries
                .iter()
                .map(|text| HistoryEntry {
                    run: RunId::new(),
                    text: (*text).to_owned(),
                    surface: SurfaceId::new(),
                    workspace: None,
                    cwd: None,
                    started_at: Some(Timestamp(1)),
                    status: RunStatus::Succeeded,
                })
                .collect(),
            more: false,
        };
        self.editor.update_in(self.cx, |editor, window, cx| {
            editor.supply_history(id, page, window, cx);
        });
        self.draw();
    }

    fn completion_request(&mut self) -> (u64, CompletionRequest) {
        self.take_events()
            .into_iter()
            .find_map(|event| match event {
                EditorEvent::CompletionRequested { id, request } => Some((id, request)),
                _ => None,
            })
            .expect("a completion request")
    }

    /// Kernel items that replace `replaced` (the end of the text before the caret).
    fn supply_completions(&mut self, id: u64, replaced: &str, items: &[&str]) {
        let answer = Completions {
            items: items
                .iter()
                .map(|text| CompletionItem {
                    text: (*text).to_owned(),
                    replace_before: replaced.len() as u32,
                    replace_after: 0,
                    display: None,
                    description: None,
                    kind: Some(CompletionKind::Command),
                    source: CompletionSource::Kernel,
                })
                .collect(),
            truncated: false,
            kernel: KernelCompletion::Answered,
        };
        self.editor.update_in(self.cx, |editor, window, cx| {
            editor.supply_completions(id, answer, window, cx);
        });
        self.draw();
    }
}

#[gpui::test]
fn typed_text_and_keys_edit_and_enter_submits(cx: &mut TestAppContext) {
    let mut t = open(cx);
    t.keys("e c h o");
    assert_eq!(t.text(), "echo");
    t.keys("space");
    t.type_text("hi");
    t.keys("shift-enter");
    t.type_text("two");
    assert_eq!(t.text(), "echo hi\ntwo");
    t.take_events();
    t.keys("enter");
    assert_eq!(t.take_events(), vec![EditorEvent::Submit("echo hi\ntwo".into())]);
    assert_eq!(t.text(), "");
    // Blank text is not submitted.
    t.keys("space enter");
    assert_eq!(t.take_events(), vec![]);
}

#[gpui::test]
fn editing_keys_follow_windows_conventions(cx: &mut TestAppContext) {
    let mut t = open(cx);
    t.type_text("git commit");
    t.keys("ctrl-left backspace");
    assert_eq!(t.text(), "gitcommit");
    t.keys("ctrl-z");
    assert_eq!(t.text(), "git commit");
    t.keys("ctrl-y");
    assert_eq!(t.text(), "gitcommit");
    t.keys("ctrl-a delete");
    assert_eq!(t.text(), "");
    t.type_text("a b");
    t.keys("home shift-end ctrl-c");
    assert_eq!(t.cx.read_from_clipboard().and_then(|item| item.text()), Some("a b".into()));
    t.keys("ctrl-x");
    assert_eq!(t.text(), "");
    t.keys("ctrl-v ctrl-v");
    assert_eq!(t.text(), "a ba b");
    t.keys("ctrl-backspace");
    assert_eq!(t.text(), "a ba ");
}

#[gpui::test]
fn ctrl_c_in_an_empty_editor_asks_to_interrupt(cx: &mut TestAppContext) {
    let mut t = open(cx);
    t.keys("ctrl-c");
    assert_eq!(t.take_events(), vec![EditorEvent::Interrupt]);
    t.type_text("x");
    t.take_events();
    t.keys("ctrl-c");
    assert_eq!(t.take_events(), vec![]);
}

#[gpui::test]
fn up_and_down_walk_history_and_keep_the_draft(cx: &mut TestAppContext) {
    let mut t = open(cx);
    t.type_text("draft");
    t.keys("up");
    let request = t.history_request();
    assert_eq!(request.text, None);
    t.supply_history(request.id, &["cargo build", "git status", "ls"]);
    assert_eq!(t.text(), "cargo build");
    t.keys("up up");
    assert_eq!(t.text(), "ls");
    t.keys("up");
    assert_eq!(t.text(), "ls");
    t.keys("down down down");
    assert_eq!(t.text(), "draft");
    // An answer for an old request is ignored.
    t.supply_history(request.id, &["stale"]);
    assert_eq!(t.text(), "draft");
}

#[gpui::test]
fn up_moves_between_lines_before_it_walks_history(cx: &mut TestAppContext) {
    let mut t = open(cx);
    t.type_text("one");
    t.keys("shift-enter");
    t.type_text("two");
    t.take_events();
    t.keys("up");
    assert_eq!(t.take_events(), vec![], "the caret moved to the first line");
    let caret = t.editor.read_with(t.cx, |editor, _| editor.caret());
    assert_eq!(caret, 3);
    t.keys("up");
    let request = t.history_request();
    t.supply_history(request.id, &["earlier"]);
    assert_eq!(t.text(), "earlier");
    t.keys("down");
    assert_eq!(t.text(), "one\ntwo");
}

#[gpui::test]
fn ctrl_r_searches_history_and_enter_takes_the_match(cx: &mut TestAppContext) {
    let mut t = open(cx);
    t.type_text("draft");
    t.keys("ctrl-r");
    let first = t.history_request();
    t.supply_history(first.id, &["ls", "cargo build"]);
    t.type_text("car");
    let request = t.history_request();
    assert_eq!(searched(&request), Some("car"));
    t.supply_history(request.id, &["cargo build", "cargo test"]);
    let shown = t.editor.read_with(t.cx, |editor, _| editor.search_match().map(str::to_owned));
    assert_eq!(shown.as_deref(), Some("cargo build"));
    assert_eq!(t.text(), "draft", "the editor keeps its text while searching");
    t.keys("ctrl-r");
    t.keys("enter");
    assert_eq!(t.text(), "cargo test");
    assert!(t.editor.read_with(t.cx, |editor, _| editor.search_query().is_none()));
    // Escape gives the draft back.
    t.keys("ctrl-r");
    let request = t.history_request();
    t.supply_history(request.id, &["zzz"]);
    t.keys("escape");
    assert_eq!(t.text(), "cargo test");
}

#[gpui::test]
fn tab_completes_with_a_list_that_filters_and_takes_the_choice(cx: &mut TestAppContext) {
    let mut t = open(cx);
    t.type_text("Get-Ch");
    t.keys("tab");
    let (id, request) = t.completion_request();
    assert_eq!((request.before.as_str(), request.after.as_str()), ("Get-Ch", ""));
    t.supply_completions(id, "Get-Ch", &["Get-ChildItem", "Get-Checkpoint", "Get-Character"]);
    assert!(t.editor.read_with(t.cx, |editor, _| editor.is_completing()));
    t.type_text("e");
    let rows = t.editor.read_with(t.cx, |editor, _| editor.completion_rows());
    let (rows, selected) = rows.expect("the list is open");
    assert_eq!(rows.iter().map(|item| item.text.as_str()).collect::<Vec<_>>(), ["Get-Checkpoint"]);
    assert_eq!(selected, Some(0));
    t.keys("enter");
    assert_eq!(t.text(), "Get-Checkpoint");
    assert!(!t.editor.read_with(t.cx, |editor, _| editor.is_completing()));
    assert_eq!(t.take_events().iter().filter(|e| matches!(e, EditorEvent::Submit(_))).count(), 0);
}

#[gpui::test]
fn completion_answers_late_or_after_escape_are_ignored(cx: &mut TestAppContext) {
    let mut t = open(cx);
    t.type_text("ab");
    t.keys("tab");
    let (first, _) = t.completion_request();
    t.keys("tab");
    let (second, _) = t.completion_request();
    t.supply_completions(first, "ab", &["abc"]);
    assert_eq!(t.text(), "ab");
    t.supply_completions(second, "ab", &["abc", "abd"]);
    assert!(t.editor.read_with(t.cx, |editor, _| editor.is_completing()));
    t.keys("escape");
    assert!(!t.editor.read_with(t.cx, |editor, _| editor.is_completing()));
    t.keys("tab");
    let (third, _) = t.completion_request();
    t.keys("escape");
    t.supply_completions(third, "ab", &["abc"]);
    assert_eq!(t.text(), "ab");
    // One item is applied at once.
    t.keys("tab");
    let (fourth, _) = t.completion_request();
    t.supply_completions(fourth, "ab", &["abacus"]);
    assert_eq!(t.text(), "abacus");
}

#[gpui::test]
fn an_input_method_composition_is_marked_and_committed_once(cx: &mut TestAppContext) {
    let mut t = open(cx);
    t.editor.update_in(t.cx, |editor, window, cx| {
        editor.replace_and_mark_text_in_range(None, "に", None, window, cx);
        editor.replace_and_mark_text_in_range(None, "にほん", Some(3..3), window, cx);
        assert_eq!(editor.marked_text_range(window, cx), Some(0..3));
        editor.replace_and_mark_text_in_range(None, "日本", Some(0..2), window, cx);
    });
    t.draw();
    assert_eq!(t.text(), "日本");
    let bounds = t.editor.update_in(t.cx, |editor, window, cx| {
        editor.bounds_for_range(0..2, Default::default(), window, cx)
    });
    assert!(bounds.is_some_and(|bounds| bounds.size.width > px(0.)), "{bounds:?}");
    t.type_text("日本");
    assert_eq!(t.text(), "日本");
    let marked =
        t.editor.update_in(t.cx, |editor, window, cx| editor.marked_text_range(window, cx));
    assert_eq!(marked, None);
    t.keys("ctrl-z");
    assert_eq!(t.text(), "");
}

#[gpui::test]
fn the_prompt_and_the_draft_are_the_owners(cx: &mut TestAppContext) {
    let mut t = open(cx);
    t.editor.update(t.cx, |editor, cx| {
        editor.set_prompt(Prompt { kernel: "pwsh".into(), cwd: "C:\\src".into() }, cx);
        editor.set_text("restored", cx);
    });
    t.draw();
    assert_eq!(t.text(), "restored");
    assert_eq!(t.take_events(), vec![]);
    t.type_text("!");
    assert!(t.events.borrow().contains(&EditorEvent::DraftChanged));
    assert_eq!(Prompt { kernel: "pwsh".into(), cwd: "C:\\src".into() }.text(), "pwsh C:\\src > ");
    assert_eq!(Prompt::default().text(), "> ");
    assert_eq!(Prompt { kernel: "bash".into(), cwd: "/tmp\n".into() }.text(), "bash /tmp  > ");
}

#[gpui::test]
fn control_characters_never_become_text(cx: &mut TestAppContext) {
    let mut t = open(cx);
    t.type_text("\u{1b}a\u{7}\r");
    assert_eq!(t.text(), "a");
    t.cx.write_to_clipboard(gpui::ClipboardItem::new_string("x\r\ny\u{1b}".into()));
    t.keys("ctrl-v");
    assert_eq!(t.text(), "ax\ny");
}

/// Spec §8.4 on Linux: a selection becomes PRIMARY (moving the caret keeps it), and a middle
/// click pastes PRIMARY where it is clicked, cleaned like any paste.
#[cfg(target_os = "linux")]
#[gpui::test]
fn a_selection_becomes_primary_and_a_middle_click_pastes_it(cx: &mut TestAppContext) {
    let mut t = open(cx);
    t.type_text("echo world");
    t.keys("shift-ctrl-left");
    let primary = |t: &mut Fixture<'_>| {
        t.cx.update(|_, cx| cx.read_from_primary()).and_then(|item| item.text())
    };
    assert_eq!(primary(&mut t), Some("world".into()));
    t.keys("end");
    assert_eq!(primary(&mut t), Some("world".into()), "moving the caret keeps PRIMARY");
    t.cx.update(|_, cx| cx.write_to_primary(gpui::ClipboardItem::new_string(" -h\u{1b}".into())));
    t.editor.update_in(t.cx, |editor, window, cx| {
        let event = gpui::MouseDownEvent {
            button: gpui::MouseButton::Middle,
            position: gpui::Point::default(),
            modifiers: gpui::Modifiers::default(),
            click_count: 1,
            first_mouse: false,
        };
        editor.paste_primary(&event, window, cx);
    });
    t.draw();
    let text = t.text();
    assert!(text.contains(" -h") && !text.contains('\u{1b}'), "{text:?}");
}

/// Linux: a middle click during a history search pastes where it is clicked in the entry the
/// search shows (which becomes the text), not in the draft the search hides.
#[cfg(target_os = "linux")]
#[gpui::test]
fn a_middle_click_during_a_search_pastes_into_the_shown_entry(cx: &mut TestAppContext) {
    let mut t = open(cx);
    t.keys("ctrl-r");
    let first = t.history_request();
    t.supply_history(first.id, &["ls"]);
    t.type_text("car");
    let request = t.history_request();
    t.supply_history(request.id, &["cargo build"]);
    t.cx.update(|_, cx| cx.write_to_primary(gpui::ClipboardItem::new_string(" --release".into())));
    t.editor.update_in(t.cx, |editor, window, cx| {
        let layout = editor.current_layout().expect("the search was drawn");
        let end = layout.position("cargo build".len()).expect("the end of the entry");
        let event = gpui::MouseDownEvent {
            button: gpui::MouseButton::Middle,
            position: layout.bounds.origin + end,
            modifiers: gpui::Modifiers::default(),
            click_count: 1,
            first_mouse: false,
        };
        editor.paste_primary(&event, window, cx);
    });
    t.draw();
    assert_eq!(t.text(), "cargo build --release");
}

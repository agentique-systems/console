//! The spike window (spec §3.3, §3.5, §8.3–§8.5): an input editor and a live cell, both on
//! GPUI's input-handler path for input methods, and a polite, rate-limited live region.
//!
//! Everything observable goes to the journal: GPUI's key events (with the native key message),
//! every input-handler call, the editor's state after each change, the `KeyEvent`s and texts the
//! live cell would send to the session host, and each announcement.

use std::collections::{HashSet, VecDeque};
use std::ops::Range;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use console_domain::input::{Key, KeyAction, KeyEvent, Modifiers};
use gpui::{
    App, Bounds, Context, Element, ElementId, ElementInputHandler, Entity, EntityInputHandler,
    FocusHandle, GlobalElementId, InspectorElementId, IntoElement, KeyBinding, KeyDownEvent,
    KeyUpEvent, LayoutId, ModifiersChangedEvent, MouseButton, MouseDownEvent, PaintQuad, Pixels,
    Render, Role, ShapedLine, SharedString, Style, Task, TextAlign, TextRun, TitlebarOptions,
    UTF16Selection, UnderlineStyle, Window, WindowBounds, WindowOptions, accesskit, actions, div,
    fill, point, prelude::*, px, relative, rgb, rgba, size,
};
use serde_json::json;
use unicode_segmentation::UnicodeSegmentation as _;

use crate::journal;
use crate::keys::{self, NativeKey};

/// Which area has the keyboard focus when the window opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Area {
    Editor,
    Live,
}

impl Area {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Area::Editor => "editor",
            Area::Live => "live",
        }
    }
}

/// Command line of `text_input app`.
pub(crate) struct AppArgs {
    log: PathBuf,
    focus: Area,
    /// Shortest time between two announcements of the live region *(tunable)*.
    announce_interval: Duration,
    /// The app quits by itself after this long, so a driver that died leaves nothing running.
    exit_after: Duration,
    /// Keep a Win32 system caret at the text caret (`--system-caret on`).
    system_caret: bool,
}

/// Whether the text areas keep a Win32 system caret at their caret.
static SYSTEM_CARET: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn place_system_caret(bounds: &Bounds<Pixels>, x: Pixels, window: &Window) {
    if SYSTEM_CARET.load(std::sync::atomic::Ordering::Relaxed) {
        let scale = window.scale_factor();
        keys::place_system_caret(
            x.as_f32() * scale,
            bounds.top().as_f32() * scale,
            bounds.size.height.as_f32() * scale,
        );
    }
}

pub(crate) fn parse_args(args: &[String]) -> Result<AppArgs, String> {
    let mut parsed = AppArgs {
        log: PathBuf::new(),
        focus: Area::Editor,
        announce_interval: Duration::from_millis(1000),
        exit_after: Duration::from_secs(120),
        system_caret: false,
    };
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        let value = args.next().ok_or_else(|| format!("{flag} needs a value"))?;
        let invalid = || format!("invalid value for {flag}: {value}");
        match flag.as_str() {
            "--log" => parsed.log = PathBuf::from(value),
            "--focus" => {
                parsed.focus = match value.as_str() {
                    "editor" => Area::Editor,
                    "live" => Area::Live,
                    _ => return Err(invalid()),
                }
            }
            "--announce-ms" => {
                parsed.announce_interval =
                    Duration::from_millis(value.parse().map_err(|_| invalid())?)
            }
            "--exit-after" => {
                parsed.exit_after = Duration::from_secs(value.parse().map_err(|_| invalid())?)
            }
            "--system-caret" => {
                parsed.system_caret = match value.as_str() {
                    "on" => true,
                    "off" => false,
                    _ => return Err(invalid()),
                }
            }
            _ => return Err(format!("unknown option {flag}")),
        }
    }
    if parsed.log.as_os_str().is_empty() {
        return Err("--log is required".into());
    }
    Ok(parsed)
}

actions!(
    spike_editor,
    [
        /// Deletes the grapheme before the caret, or the selection.
        Backspace,
        /// Deletes the grapheme after the caret, or the selection.
        Delete,
        /// Moves the caret one grapheme left.
        Left,
        /// Moves the caret one grapheme right.
        Right,
        /// Extends the selection one grapheme left.
        SelectLeft,
        /// Extends the selection one grapheme right.
        SelectRight,
        /// Moves the caret to the start.
        Home,
        /// Moves the caret to the end.
        End,
        /// Selects from the caret to the start.
        SelectToStart,
        /// Selects everything.
        SelectAll,
        /// Submits the text (logged; the text stays).
        Submit,
    ]
);

const EDITOR_CONTEXT: &str = "SpikeEditor";

pub(crate) fn run(args: AppArgs) -> Result<(), String> {
    journal::init(&args.log).map_err(|error| format!("cannot create the log: {error}"))?;
    let hook = keys::install_hook();
    journal::write("hook", json!({"installed": hook.is_ok(), "error": hook.err()}));
    SYSTEM_CARET.store(args.system_caret, std::sync::atomic::Ordering::Relaxed);
    journal::write("options", json!({"system_caret": args.system_caret}));

    gpui_platform::application().run(move |cx: &mut App| {
        let context = Some(EDITOR_CONTEXT);
        cx.bind_keys([
            KeyBinding::new("backspace", Backspace, context),
            KeyBinding::new("delete", Delete, context),
            KeyBinding::new("left", Left, context),
            KeyBinding::new("right", Right, context),
            KeyBinding::new("shift-left", SelectLeft, context),
            KeyBinding::new("shift-right", SelectRight, context),
            KeyBinding::new("home", Home, context),
            KeyBinding::new("end", End, context),
            KeyBinding::new("shift-home", SelectToStart, context),
            KeyBinding::new("ctrl-a", SelectAll, context),
            KeyBinding::new("enter", Submit, context),
        ]);

        let bounds = Bounds::centered(None, size(px(760.), px(520.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions { title: Some("Spike I".into()), ..Default::default() }),
            focus: true,
            show: true,
            ..Default::default()
        };
        let interval = args.announce_interval;
        let window = match cx
            .open_window(options, |window, cx| cx.new(|cx| SpikeView::new(interval, window, cx)))
        {
            Ok(window) => window,
            Err(error) => {
                journal::write("error", json!({"error": error.to_string()}));
                cx.quit();
                return;
            }
        };

        let focus = args.focus;
        let opened = window.update(cx, |view, window, cx| {
            let handle = match focus {
                Area::Editor => view.editor.read(cx).focus.clone(),
                Area::Live => view.live.read(cx).focus.clone(),
            };
            window.focus(&handle, cx);
            window.activate_window();
            journal::write(
                "ready",
                json!({
                    "pid": std::process::id(),
                    "focus": focus.as_str(),
                    "scale": window.scale_factor(),
                    "layout_id": cx.keyboard_layout().id(),
                    "layout_name": cx.keyboard_layout().name(),
                    "klid": keys::layout_id(),
                }),
            );
        });
        if let Err(error) = opened {
            journal::write("error", json!({"error": error.to_string()}));
        }
        cx.activate(true);

        cx.on_keyboard_layout_change(|cx| {
            journal::write(
                "layout",
                json!({
                    "layout_id": cx.keyboard_layout().id(),
                    "layout_name": cx.keyboard_layout().name(),
                    "klid": keys::layout_id(),
                }),
            );
        })
        .detach();

        let exit_after = args.exit_after;
        cx.spawn(async move |cx| {
            cx.background_executor().timer(exit_after).await;
            journal::write("exit", json!({"reason": "exit-after"}));
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
    Ok(())
}

struct SpikeView {
    editor: Entity<Editor>,
    live: Entity<LiveCell>,
}

impl SpikeView {
    fn new(announce_interval: Duration, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let editor = cx.new(Editor::new);
        let live = cx.new(|cx| LiveCell::new(announce_interval, cx));
        Self { editor, live }
    }
}

impl Render for SpikeView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap(px(6.))
            .p(px(8.))
            .bg(rgb(0xf3f3f3))
            .text_color(rgb(0x111111))
            .text_size(px(16.))
            .child("Input editor")
            .child(self.editor.clone())
            .child("Live cell")
            .child(self.live.clone())
    }
}

// ---------------------------------------------------------------------------------------------
// Text helpers

fn utf16_to_utf8(text: &str, offset: usize) -> usize {
    let mut utf16 = 0;
    for (index, c) in text.char_indices() {
        if utf16 >= offset {
            return index;
        }
        utf16 += c.len_utf16();
    }
    text.len()
}

fn utf8_to_utf16(text: &str, offset: usize) -> usize {
    text[..offset.min(text.len())].encode_utf16().count()
}

fn range_from_utf16(text: &str, range: &Range<usize>) -> Range<usize> {
    utf16_to_utf8(text, range.start)..utf16_to_utf8(text, range.end)
}

fn range_to_utf16(text: &str, range: &Range<usize>) -> Range<usize> {
    utf8_to_utf16(text, range.start)..utf8_to_utf16(text, range.end)
}

fn bounds_json(bounds: &Bounds<Pixels>) -> serde_json::Value {
    json!([
        bounds.origin.x.as_f32(),
        bounds.origin.y.as_f32(),
        bounds.size.width.as_f32(),
        bounds.size.height.as_f32()
    ])
}

fn range_json(range: &Option<Range<usize>>) -> serde_json::Value {
    match range {
        Some(range) => json!([range.start, range.end]),
        None => serde_json::Value::Null,
    }
}

/// The editor's text as an AccessKit text run with the selection (spec §8.5 "the input editor
/// as an editable text field"): UI Automation's Value and Text patterns come from this.
fn text_field_a11y(builder: &mut gpui::A11ySubtreeBuilder, text: &str, anchor: usize, head: usize) {
    let run_id = builder.synthetic_node_id("text");
    let mut run = accesskit::Node::new(accesskit::Role::TextRun);
    run.set_value(text.to_owned());
    let lengths: Vec<u8> =
        text.graphemes(true).map(|g| u8::try_from(g.len()).unwrap_or(u8::MAX)).collect();
    run.set_character_lengths(lengths);
    builder.push_child(run_id, run);
    let index = |byte: usize| text.grapheme_indices(true).take_while(|(i, _)| *i < byte).count();
    builder.parent_node().set_text_selection(accesskit::TextSelection {
        anchor: accesskit::TextPosition { node: run_id, character_index: index(anchor) },
        focus: accesskit::TextPosition { node: run_id, character_index: index(head) },
    });
}

// ---------------------------------------------------------------------------------------------
// The input editor (spec §3.3)

struct Editor {
    focus: FocusHandle,
    content: String,
    selected: Range<usize>,
    reversed: bool,
    marked: Option<Range<usize>>,
    last_layout: Option<ShapedLine>,
    last_bounds: Option<Bounds<Pixels>>,
}

impl Editor {
    fn new(cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
            content: String::new(),
            selected: 0..0,
            reversed: false,
            marked: None,
            last_layout: None,
            last_bounds: None,
        }
    }

    fn cursor(&self) -> usize {
        if self.reversed { self.selected.start } else { self.selected.end }
    }

    fn log_state(&self) {
        journal::write(
            "editor",
            json!({
                "content": self.content,
                "selected": [self.selected.start, self.selected.end],
                "reversed": self.reversed,
                "marked": range_json(&self.marked),
            }),
        );
    }

    fn move_to(&mut self, offset: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.selected = offset..offset;
        self.reversed = false;
        window.notify_text_selection_changed(&self.focus);
        self.log_state();
        cx.notify();
    }

    fn select_to(&mut self, offset: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.reversed {
            self.selected.start = offset;
        } else {
            self.selected.end = offset;
        }
        if self.selected.end < self.selected.start {
            self.reversed = !self.reversed;
            self.selected = self.selected.end..self.selected.start;
        }
        window.notify_text_selection_changed(&self.focus);
        self.log_state();
        cx.notify();
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .rev()
            .find_map(|(index, _)| (index < offset).then_some(index))
            .unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .find_map(|(index, _)| (index > offset).then_some(index))
            .unwrap_or(self.content.len())
    }

    /// Replaces `range` (or the marked text, or the selection) with `text`; the caret follows.
    fn replace(&mut self, range: Option<Range<usize>>, text: &str) -> Range<usize> {
        let range = range.or(self.marked.clone()).unwrap_or(self.selected.clone());
        self.content.replace_range(range.clone(), text);
        let end = range.start + text.len();
        self.selected = end..end;
        self.reversed = false;
        self.marked = None;
        range
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected.is_empty() {
            let previous = self.previous_boundary(self.cursor());
            self.select_to(previous, window, cx);
        }
        self.replace(None, "");
        window.notify_text_input_changed(&self.focus);
        self.log_state();
        cx.notify();
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected.is_empty() {
            let next = self.next_boundary(self.cursor());
            self.select_to(next, window, cx);
        }
        self.replace(None, "");
        window.notify_text_input_changed(&self.focus);
        self.log_state();
        cx.notify();
    }

    fn left(&mut self, _: &Left, window: &mut Window, cx: &mut Context<Self>) {
        let target = if self.selected.is_empty() {
            self.previous_boundary(self.cursor())
        } else {
            self.selected.start
        };
        self.move_to(target, window, cx);
    }

    fn right(&mut self, _: &Right, window: &mut Window, cx: &mut Context<Self>) {
        let target = if self.selected.is_empty() {
            self.next_boundary(self.cursor())
        } else {
            self.selected.end
        };
        self.move_to(target, window, cx);
    }

    fn select_left(&mut self, _: &SelectLeft, window: &mut Window, cx: &mut Context<Self>) {
        let target = self.previous_boundary(self.cursor());
        self.select_to(target, window, cx);
    }

    fn select_right(&mut self, _: &SelectRight, window: &mut Window, cx: &mut Context<Self>) {
        let target = self.next_boundary(self.cursor());
        self.select_to(target, window, cx);
    }

    fn home(&mut self, _: &Home, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, window, cx);
    }

    fn end(&mut self, _: &End, window: &mut Window, cx: &mut Context<Self>) {
        let end = self.content.len();
        self.move_to(end, window, cx);
    }

    fn select_to_start(&mut self, _: &SelectToStart, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(0, window, cx);
    }

    fn select_all(&mut self, _: &SelectAll, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, window, cx);
        let end = self.content.len();
        self.select_to(end, window, cx);
    }

    fn submit(&mut self, _: &Submit, _window: &mut Window, _cx: &mut Context<Self>) {
        journal::write("submit", json!({"area": "editor", "content": self.content}));
    }

    fn key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, _cx: &mut Context<Self>) {
        log_gpui_key_down("editor", event, self.marked.is_some());
    }

    fn key_up(&mut self, event: &KeyUpEvent, _window: &mut Window, _cx: &mut Context<Self>) {
        log_gpui_key_up("editor", event);
    }
}

impl EntityInputHandler for Editor {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = range_from_utf16(&self.content, &range_utf16);
        actual_range.replace(range_to_utf16(&self.content, &range));
        journal::write(
            "ime",
            json!({"area": "editor", "op": "text_for_range", "range": [range_utf16.start, range_utf16.end]}),
        );
        Some(self.content[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: range_to_utf16(&self.content, &self.selected),
            reversed: self.reversed,
        })
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        journal::write(
            "ime",
            json!({"area": "editor", "op": "set_selected", "range": [range_utf16.start, range_utf16.end]}),
        );
        self.selected = range_from_utf16(&self.content, &range_utf16);
        self.reversed = false;
        window.notify_text_selection_changed(&self.focus);
        self.log_state();
        cx.notify();
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.content.encode_utf16().count())
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked.as_ref().map(|range| range_to_utf16(&self.content, range))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        journal::write("ime", json!({"area": "editor", "op": "unmark"}));
        self.marked = None;
        window.notify_text_input_changed(&self.focus);
        self.log_state();
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        journal::write(
            "ime",
            json!({"area": "editor", "op": "replace", "range": range_json(&range_utf16), "text": text}),
        );
        let range = range_utf16.as_ref().map(|range| range_from_utf16(&self.content, range));
        self.replace(range, text);
        window.notify_text_input_changed(&self.focus);
        self.log_state();
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        journal::write(
            "ime",
            json!({
                "area": "editor",
                "op": "mark",
                "range": range_json(&range_utf16),
                "text": text,
                "selected": range_json(&new_selected_range_utf16),
            }),
        );
        let range = range_utf16
            .as_ref()
            .map(|range| range_from_utf16(&self.content, range))
            .or(self.marked.clone())
            .unwrap_or(self.selected.clone());
        self.content.replace_range(range.clone(), text);
        self.marked = (!text.is_empty()).then(|| range.start..range.start + text.len());
        let start16 = utf8_to_utf16(&self.content, range.start);
        let len16 = text.encode_utf16().count();
        self.selected = match new_selected_range_utf16 {
            Some(selected) => range_from_utf16(
                &self.content,
                &(start16 + selected.start.min(len16)..start16 + selected.end.min(len16)),
            ),
            None => range.start + text.len()..range.start + text.len(),
        };
        self.reversed = false;
        window.notify_text_input_changed(&self.focus);
        // The candidate window follows the caret during composition.
        window.invalidate_character_coordinates();
        self.log_state();
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let layout = self.last_layout.as_ref()?;
        let range = range_from_utf16(&self.content, &range_utf16);
        let result = Bounds::from_corners(
            point(bounds.left() + layout.x_for_index(range.start), bounds.top()),
            point(bounds.left() + layout.x_for_index(range.end), bounds.bottom()),
        );
        journal::write(
            "ime",
            json!({
                "area": "editor",
                "op": "bounds_for_range",
                "range": [range_utf16.start, range_utf16.end],
                "bounds": bounds_json(&result),
            }),
        );
        Some(result)
    }

    fn character_index_for_point(
        &mut self,
        position: gpui::Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let local = self.last_bounds?.localize(&position)?;
        let layout = self.last_layout.as_ref()?;
        let index = layout.closest_index_for_x(local.x);
        Some(utf8_to_utf16(&self.content, index))
    }
}

impl Render for Editor {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let text = self.content.clone();
        let (anchor, head) = if self.reversed {
            (self.selected.end, self.selected.start)
        } else {
            (self.selected.start, self.selected.end)
        };
        div()
            .id("editor")
            .role(Role::TextInput)
            .accessibility_id("editor")
            .aria_label("Input editor")
            .key_context(EDITOR_CONTEXT)
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::select_to_start))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::submit))
            .capture_key_down(cx.listener(Self::key_down))
            .capture_key_up(cx.listener(Self::key_up))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, window, cx| window.focus(&this.focus, cx)),
            )
            .a11y_synthetic_children(move |builder| text_field_a11y(builder, &text, anchor, head))
            .w_full()
            .h(px(40.))
            .p(px(4.))
            .bg(rgb(0xffffff))
            .border_1()
            .border_color(rgb(0x808080))
            .line_height(px(30.))
            .text_size(px(22.))
            .child(EditorElement { editor: cx.entity() })
    }
}

struct EditorElement {
    editor: Entity<Editor>,
}

struct LinePrepaint {
    line: Option<ShapedLine>,
    cursor: Option<PaintQuad>,
    selection: Option<PaintQuad>,
}

impl IntoElement for EditorElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

/// The text runs of a line whose `marked` byte range is underlined (the composition).
fn runs_with_marked(
    text_len: usize,
    marked: Option<Range<usize>>,
    window: &Window,
) -> Vec<TextRun> {
    let style = window.text_style();
    let run = TextRun {
        len: text_len,
        font: style.font(),
        color: style.color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let Some(marked) = marked else {
        return vec![run];
    };
    vec![
        TextRun { len: marked.start, ..run.clone() },
        TextRun {
            len: marked.end - marked.start,
            underline: Some(UnderlineStyle {
                color: Some(run.color),
                thickness: px(2.),
                wavy: false,
            }),
            ..run.clone()
        },
        TextRun { len: text_len - marked.end, ..run },
    ]
    .into_iter()
    .filter(|run| run.len > 0)
    .collect()
}

impl Element for EditorElement {
    type RequestLayoutState = ();
    type PrepaintState = LinePrepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = window.line_height().into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let editor = self.editor.read(cx);
        let content: SharedString = editor.content.clone().into();
        let selected = editor.selected.clone();
        let cursor = editor.cursor();
        let runs = runs_with_marked(content.len(), editor.marked.clone(), window);
        let font_size = window.text_style().font_size.to_pixels(window.rem_size());
        let line = window.text_system().shape_line(content, font_size, &runs, None);
        let (selection, cursor) = if selected.is_empty() {
            let x = bounds.left() + line.x_for_index(cursor);
            let caret = Bounds::new(point(x, bounds.top()), size(px(2.), bounds.size.height));
            (None, Some(fill(caret, rgb(0x2050ff))))
        } else {
            let area = Bounds::from_corners(
                point(bounds.left() + line.x_for_index(selected.start), bounds.top()),
                point(bounds.left() + line.x_for_index(selected.end), bounds.bottom()),
            );
            (Some(fill(area, rgba(0x3311ff30))), None)
        };
        LinePrepaint { line: Some(line), cursor, selection }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus = self.editor.read(cx).focus.clone();
        window.handle_input(&focus, ElementInputHandler::new(bounds, self.editor.clone()), cx);
        if let Some(selection) = prepaint.selection.take() {
            window.paint_quad(selection);
        }
        let Some(line) = prepaint.line.take() else {
            return;
        };
        let _ = line.paint(bounds.origin, window.line_height(), TextAlign::Left, None, window, cx);
        if focus.is_focused(window) {
            let cursor = self.editor.read(cx).cursor();
            place_system_caret(&bounds, bounds.left() + line.x_for_index(cursor), window);
            if let Some(cursor) = prepaint.cursor.take() {
                window.paint_quad(cursor);
            }
        }
        self.editor.update(cx, |editor, _cx| {
            editor.last_layout = Some(line);
            editor.last_bounds = Some(bounds);
        });
    }
}

// ---------------------------------------------------------------------------------------------
// The live cell (spec §3.5, §5.5, §8.3 item 4, §8.5)

/// The prompt drawn before the live cell's composition.
const PROMPT: &str = "> ";
/// Lines of past events shown in the live cell.
const SHOWN_LINES: usize = 9;
/// Longest announcement, in characters *(tunable)*.
const MAX_ANNOUNCEMENT: usize = 200;

fn log_gpui_key_down(area: &str, event: &KeyDownEvent, composing: bool) {
    journal::write(
        "gpui_key_down",
        json!({
            "area": area,
            "key": event.keystroke.key,
            "key_char": event.keystroke.key_char,
            "gpui_modifiers": keys::gpui_modifiers_json(&event.keystroke.modifiers),
            "is_held": event.is_held,
            "prefer_character_input": event.prefer_character_input,
            "native": keys::current_native(false).map(|native| native.json()),
            "hooked": keys::hooked_native(false).map(|native| native.json()),
            "patched": keys::patched_native(false).map(|native| native.json()),
            "sides": keys::modifier_names(keys::modifiers()),
            "composing": composing,
        }),
    );
}

fn log_gpui_key_up(area: &str, event: &KeyUpEvent) {
    journal::write(
        "gpui_key_up",
        json!({
            "area": area,
            "key": event.keystroke.key,
            "gpui_modifiers": keys::gpui_modifiers_json(&event.keystroke.modifiers),
            "native": keys::current_native(true).map(|native| native.json()),
            "hooked": keys::hooked_native(true).map(|native| native.json()),
            "patched": keys::patched_native(true).map(|native| native.json()),
        }),
    );
}

/// Identifies a pressed key so that its release can be paired with the press: the physical key
/// when Windows told us, else the key.
fn press_id(native: Option<&NativeKey>, key: Key) -> u64 {
    match native {
        Some(native) => u64::from(native.scan) | (u64::from(native.extended) << 8),
        None => {
            let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
            for byte in keys::key_name(key).bytes() {
                hash = (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
            }
            hash | (1 << 63)
        }
    }
}

struct LiveCell {
    focus: FocusHandle,
    lines: VecDeque<String>,
    /// The input method's composition, drawn at the prompt.
    marked: Option<String>,
    /// A key left to the text path: it is sent once the text it produced has arrived (at the
    /// next key-down, its own key-up, or never if the window goes away).
    pending: Option<(u64, KeyEvent)>,
    /// Keys whose press was sent; a release is sent only for these.
    pressed: HashSet<u64>,
    prompt_layout: Option<ShapedLine>,
    announce_interval: Duration,
    unannounced: String,
    announcement: String,
    announcements: u64,
    last_announce: Option<Instant>,
    announce_task: Option<Task<()>>,
}

impl LiveCell {
    fn new(announce_interval: Duration, cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
            lines: VecDeque::new(),
            marked: None,
            pending: None,
            pressed: HashSet::new(),
            prompt_layout: None,
            announce_interval,
            unannounced: String::new(),
            announcement: String::new(),
            announcements: 0,
            last_announce: None,
            announce_task: None,
        }
    }

    fn show(&mut self, line: String) {
        if self.lines.len() == SHOWN_LINES {
            self.lines.pop_front();
        }
        self.lines.push_back(line);
    }

    fn key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        log_gpui_key_down("live", event, self.marked.is_some());
        let native = keys::current_native(false);
        let modifiers = keys::modifiers();
        self.flush_pending(cx);
        let Some(key) = keys::key(&event.keystroke.key, native.as_ref()) else {
            journal::write("unmapped_key", json!({"key": event.keystroke.key}));
            return;
        };
        let id = press_id(native.as_ref(), key);
        self.pressed.insert(id);
        let action = if event.is_held { KeyAction::Repeat } else { KeyAction::Press };
        let command = modifiers.ctrl()
            || modifiers.alt()
            || modifiers.contains(Modifiers::SUPER_LEFT)
            || modifiers.contains(Modifiers::SUPER_RIGHT);
        let mut key_event = KeyEvent {
            key,
            action,
            modifiers,
            text: String::new(),
            physical: native.and_then(|native| native.physical()),
            shifted: None,
            windows_vk: None,
        };
        if event.keystroke.key_char.is_some() && !command {
            // The text arrives through the input handler (WM_CHAR after TranslateMessage, with
            // dead keys and AltGr applied). One source of text: the key-down is not stopped.
            self.pending = Some((id, key_event));
        } else {
            key_event.text = event.keystroke.key_char.clone().unwrap_or_default();
            self.emit_key(key_event, false, cx);
            cx.stop_propagation();
        }
    }

    fn key_up(&mut self, event: &KeyUpEvent, _window: &mut Window, cx: &mut Context<Self>) {
        log_gpui_key_up("live", event);
        let native = keys::current_native(true);
        let Some(key) = keys::key(&event.keystroke.key, native.as_ref()) else {
            return;
        };
        let id = press_id(native.as_ref(), key);
        if self.pending.as_ref().is_some_and(|(pending, _)| *pending == id) {
            self.flush_pending(cx);
        }
        if !self.pressed.remove(&id) {
            // A release whose press the live cell never saw: an input method consumed the press.
            journal::write(
                "orphan_release",
                json!({"key": keys::key_name(key), "native": native.map(|native| native.json())}),
            );
            return;
        }
        let release = KeyEvent {
            key,
            action: KeyAction::Release,
            modifiers: keys::modifiers(),
            text: String::new(),
            physical: native.and_then(|native| native.physical()),
            shifted: None,
            windows_vk: None,
        };
        self.emit_key(release, false, cx);
        cx.stop_propagation();
    }

    fn modifiers_changed(
        &mut self,
        event: &ModifiersChangedEvent,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        let native = keys::current_native(false).or_else(|| keys::current_native(true));
        journal::write(
            "modifiers_changed",
            json!({
                "gpui_modifiers": keys::gpui_modifiers_json(&event.modifiers),
                "sides": keys::modifier_names(keys::modifiers()),
                "native": native.map(|native| native.json()),
            }),
        );
    }

    fn flush_pending(&mut self, cx: &mut Context<Self>) {
        if let Some((_, event)) = self.pending.take() {
            let dead = event.text.is_empty();
            self.emit_key(event, dead, cx);
        }
    }

    fn emit_key(&mut self, event: KeyEvent, dead: bool, cx: &mut Context<Self>) {
        journal::write(
            "key_event",
            json!({"area": "live", "event": keys::key_event_json(&event), "dead": dead}),
        );
        let name = keys::key_name(event.key);
        let mods = keys::modifier_names(event.modifiers).join("+");
        self.show(format!("{:?} {name} [{mods}] {:?}", event.action, event.text));
        if event.action != KeyAction::Release {
            let echo = if event.text.is_empty() { format!("<{name}>") } else { event.text.clone() };
            self.output(&echo, cx);
        }
        cx.notify();
    }

    fn emit_text(&mut self, text: &str, cx: &mut Context<Self>) {
        journal::write("text_event", json!({"area": "live", "text": text}));
        self.show(format!("TEXT {text:?}"));
        self.output(text, cx);
        cx.notify();
    }

    /// New output of the "program": announced politely, at most once per interval; output that
    /// arrives in between is coalesced into the next announcement (spec §8.5).
    fn output(&mut self, text: &str, cx: &mut Context<Self>) {
        self.unannounced.push_str(text);
        if self.announce_task.is_some() {
            return;
        }
        let wait = self
            .last_announce
            .map_or(Duration::ZERO, |last| self.announce_interval.saturating_sub(last.elapsed()));
        if wait.is_zero() {
            self.announce(cx);
            return;
        }
        self.announce_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |this, cx| {
                this.announce_task = None;
                this.announce(cx);
            });
        }));
    }

    fn announce(&mut self, cx: &mut Context<Self>) {
        if self.unannounced.is_empty() {
            return;
        }
        let skip = self.unannounced.chars().count().saturating_sub(MAX_ANNOUNCEMENT);
        self.announcement = self.unannounced.chars().skip(skip).collect();
        self.unannounced.clear();
        self.last_announce = Some(Instant::now());
        self.announcements += 1;
        journal::write("announce", json!({"text": self.announcement, "count": self.announcements}));
        cx.notify();
    }
}

impl EntityInputHandler for LiveCell {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let marked = self.marked.clone().unwrap_or_default();
        let range = range_from_utf16(&marked, &range_utf16);
        actual_range.replace(range_to_utf16(&marked, &range));
        journal::write(
            "ime",
            json!({"area": "live", "op": "text_for_range", "range": [range_utf16.start, range_utf16.end]}),
        );
        Some(marked[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let end = self.marked.as_deref().map_or(0, |marked| marked.encode_utf16().count());
        Some(UTF16Selection { range: end..end, reversed: false })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked.as_deref().map(|marked| 0..marked.encode_utf16().count())
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        journal::write("ime", json!({"area": "live", "op": "unmark"}));
        self.marked = None;
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        journal::write(
            "ime",
            json!({"area": "live", "op": "replace", "range": range_json(&range_utf16), "text": text}),
        );
        self.marked = None;
        if !text.is_empty() {
            match self.pending.as_mut() {
                // The text of the key that is waiting for it (also two characters, as a dead
                // key followed by a key it does not combine with).
                Some((_, pending)) => pending.text.push_str(text),
                // Text without a key: an input method's commit, the emoji panel, VK_PACKET.
                None => self.emit_text(text, cx),
            }
        }
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        journal::write(
            "ime",
            json!({
                "area": "live",
                "op": "mark",
                "range": range_json(&range_utf16),
                "text": text,
                "selected": range_json(&new_selected_range_utf16),
            }),
        );
        self.marked = (!text.is_empty()).then(|| text.to_owned());
        window.invalidate_character_coordinates();
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let layout = self.prompt_layout.as_ref()?;
        let marked = self.marked.as_deref().unwrap_or("");
        let range = range_from_utf16(marked, &range_utf16);
        let result = Bounds::from_corners(
            point(bounds.left() + layout.x_for_index(PROMPT.len() + range.start), bounds.top()),
            point(bounds.left() + layout.x_for_index(PROMPT.len() + range.end), bounds.bottom()),
        );
        journal::write(
            "ime",
            json!({
                "area": "live",
                "op": "bounds_for_range",
                "range": [range_utf16.start, range_utf16.end],
                "bounds": bounds_json(&result),
            }),
        );
        Some(result)
    }

    fn character_index_for_point(
        &mut self,
        _position: gpui::Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

impl Render for LiveCell {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let announcement = self.announcement.clone();
        let shown = format!("announced ({}): {announcement}", self.announcements);
        div()
            .id("live-cell")
            .role(Role::Group)
            .accessibility_id("live-cell")
            .aria_label("Live cell")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .on_key_up(cx.listener(Self::key_up))
            .on_modifiers_changed(cx.listener(Self::modifiers_changed))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, window, cx| window.focus(&this.focus, cx)),
            )
            .flex()
            .flex_col()
            .w_full()
            .h(px(300.))
            .p(px(4.))
            .bg(rgb(0x1e1e1e))
            .text_color(rgb(0xe0e0e0))
            .text_size(px(14.))
            .line_height(px(20.))
            .children(self.lines.iter().cloned().map(|line| div().child(line)))
            .child(
                div()
                    .w_full()
                    .h(px(28.))
                    .text_size(px(20.))
                    .line_height(px(26.))
                    .child(LiveInputElement { cell: cx.entity() }),
            )
            .child(
                div()
                    .id("announcer")
                    .role(Role::Group)
                    .accessibility_id("announcer")
                    .aria_label("Live cell output")
                    .text_color(rgb(0x9cdcfe))
                    .child(shown)
                    .a11y_synthetic_children(move |builder| {
                        let id = builder.synthetic_node_id("announcement");
                        let mut node = accesskit::Node::new(accesskit::Role::Label);
                        node.set_value(announcement);
                        node.set_live(accesskit::Live::Polite);
                        node.set_author_id("announcement");
                        builder.push_child(id, node);
                    }),
            )
    }
}

/// The live cell's prompt line: the composition, underlined, and the input handler.
struct LiveInputElement {
    cell: Entity<LiveCell>,
}

impl IntoElement for LiveInputElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for LiveInputElement {
    type RequestLayoutState = ();
    type PrepaintState = LinePrepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = window.line_height().into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let marked = self.cell.read(cx).marked.clone().unwrap_or_default();
        let text: SharedString = format!("{PROMPT}{marked}").into();
        let marked_range = (!marked.is_empty()).then(|| PROMPT.len()..PROMPT.len() + marked.len());
        let runs = runs_with_marked(text.len(), marked_range, window);
        let font_size = window.text_style().font_size.to_pixels(window.rem_size());
        let line = window.text_system().shape_line(text.clone(), font_size, &runs, None);
        let x = bounds.left() + line.x_for_index(text.len());
        let caret = Bounds::new(point(x, bounds.top()), size(px(2.), bounds.size.height));
        LinePrepaint { line: Some(line), cursor: Some(fill(caret, rgb(0xe0e0e0))), selection: None }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus = self.cell.read(cx).focus.clone();
        window.handle_input(&focus, ElementInputHandler::new(bounds, self.cell.clone()), cx);
        let Some(line) = prepaint.line.take() else {
            return;
        };
        let _ = line.paint(bounds.origin, window.line_height(), TextAlign::Left, None, window, cx);
        if focus.is_focused(window) {
            let end = line.x_for_index(line.text.len());
            place_system_caret(&bounds, bounds.left() + end, window);
            if let Some(cursor) = prepaint.cursor.take() {
                window.paint_quad(cursor);
            }
        }
        self.cell.update(cx, |cell, _cx| cell.prompt_layout = Some(line));
    }
}

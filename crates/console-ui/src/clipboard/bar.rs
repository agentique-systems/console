//! The clipboard question as a bar at the bottom of a notebook pane's output (spec §12.2,
//! §8.5): non-modal, still while shown, never focused by itself (not even by a click),
//! answered by a click on its buttons, or from the keyboard once a user moved the focus to it
//! on purpose, or by assistive technology's default action. [`super::AnswerGuard`] decides
//! which keys, clicks, and actions count; the window becoming active or being shown again
//! starts its grace time again, as the bar appearing does.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use console_domain::ids::KernelSessionId;
use gpui::{
    AccessibleAction, App, Bounds, Context, EventEmitter, FocusHandle, Focusable, Font, FontWeight,
    KeyDownEvent, ModifiersChangedEvent, MouseButton, MouseDownEvent, Pixels, Role, SharedString,
    Subscription, Window, canvas, div, prelude::*, px, rgb,
};

use super::{AnswerGuard, QuestionKey, modifier};
use crate::terminal::default_terminal_font;

/// Stable ids of the bar's elements: GPUI element id, accessibility id, and debug selector.
pub mod bar_id {
    /// The bar (role Alert, named by its question).
    pub const BAR: &str = "console.clipboard-question";
    /// Its sentence.
    pub const HEADLINE: &str = "console.clipboard-question.headline";
    /// The framed text from the program.
    pub const TEXT: &str = "console.clipboard-question.text";
    /// *Deny* (Enter and Escape answer it too).
    pub const DENY: &str = "console.clipboard-question.deny";
    /// *Allow once for this kernel session* (Alt+A, or a click; never Enter).
    pub const ALLOW: &str = "console.clipboard-question.allow";
}

/// The key context of the focused bar; the workbench's Tab binding stays out of it.
pub const CONTEXT: &str = "ClipboardQuestion";

/// The label of the frame around the text.
pub const TEXT_LABEL: &str = "Text from the program";

/// What the bar tells assistive technology besides its question.
pub const DESCRIPTION: &str = "F6, or Ctrl+Shift+F6 from a running program, moves the focus \
                               here. Then Enter or Escape denies and Alt+A allows. Allow takes \
                               effect only once the question has stood still for a moment.";

/// The answer the user gave in the bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipboardAnswer {
    /// The kernel session asked about.
    pub kernel: KernelSessionId,
    /// *Allow once for this kernel session*; `false` is *Deny*.
    pub allow: bool,
}

/// One clipboard question (see the module documentation).
pub struct ClipboardBar {
    kernel: KernelSessionId,
    headline: String,
    preview: String,
    font: Font,
    focus: FocusHandle,
    /// Shared with the element that watches where the bar is painted.
    guard: Rc<RefCell<AnswerGuard>>,
    /// Where the bar was painted last.
    painted: Rc<Cell<Option<Bounds<Pixels>>>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ClipboardAnswer> for ClipboardBar {}

impl Focusable for ClipboardBar {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// The bits of [`modifier`] of GPUI's modifiers.
fn bits(modifiers: &gpui::Modifiers) -> u8 {
    [
        (modifiers.alt, modifier::ALT),
        (modifiers.control, modifier::CONTROL),
        (modifiers.shift, modifier::SHIFT),
        (modifiers.platform, modifier::PLATFORM),
    ]
    .into_iter()
    .filter(|(held, _)| *held)
    .fold(0, |all, (_, bit)| all | bit)
}

impl ClipboardBar {
    /// The question about `kernel`'s write: `headline` ([`super::headline`]) and `preview`
    /// ([`super::preview`]), with this grace time ([`AnswerGuard::new`]). It takes no focus.
    #[must_use]
    pub fn new(
        kernel: KernelSessionId,
        headline: String,
        preview: String,
        grace: Duration,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        let guard = Rc::new(RefCell::new(AnswerGuard::new(grace)));
        let subscriptions = vec![
            cx.on_blur(&focus, window, |bar, _, _| bar.guard.borrow_mut().blurred()),
            // A window that becomes active, or is shown again (from minimized, say), shows the
            // bar anew: the grace time starts again.
            cx.observe_window_activation(window, |bar, _, cx| bar.restart(cx)),
            cx.observe_window_visibility(window, |bar, _, _, cx| bar.restart(cx)),
        ];
        Self {
            kernel,
            headline,
            preview,
            font: default_terminal_font(cx),
            focus,
            guard,
            painted: Rc::new(Cell::new(None)),
            _subscriptions: subscriptions,
        }
    }

    /// The kernel session it asks about.
    #[must_use]
    pub fn kernel(&self) -> KernelSessionId {
        self.kernel
    }

    /// Its sentence ([`super::headline`]).
    #[must_use]
    pub fn headline(&self) -> &str {
        &self.headline
    }

    /// The text from the program as it shows it ([`super::preview`]).
    #[must_use]
    pub fn preview(&self) -> &str {
        &self.preview
    }

    /// A newer write of the same kernel session asks instead: new text starts the grace time
    /// again.
    pub fn set_text(&mut self, headline: String, preview: String, cx: &mut Context<Self>) {
        if self.headline != headline || self.preview != preview {
            self.headline = headline;
            self.preview = preview;
            self.guard.borrow_mut().changed(cx.background_executor().now());
            cx.notify();
        }
    }

    /// The bar is shown again after it was not (its pane was hidden): the grace time starts
    /// again.
    pub fn reappeared(&self, cx: &App) {
        self.restart(cx);
    }

    fn restart(&self, cx: &App) {
        self.guard.borrow_mut().changed(cx.background_executor().now());
    }

    /// A deliberate step of the user (F6, the action *Answer clipboard question*,
    /// Ctrl+Shift+F6) gives the bar the keyboard focus. Only then do keys answer, after the
    /// grace time.
    pub fn focus_deliberately(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        self.guard.borrow_mut().focused(now, bits(&window.modifiers()));
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn answer(&mut self, allow: bool, cx: &mut Context<Self>) {
        cx.emit(ClipboardAnswer { kernel: self.kernel, allow });
    }

    /// Every key on the focused bar is the bar's; only a deliberate one answers.
    fn key_down(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        cx.stop_propagation();
        let now = cx.background_executor().now();
        let modifiers = bits(&event.keystroke.modifiers);
        let answer = self.guard.borrow().key(&event.keystroke.key, modifiers, event.is_held, now);
        match answer {
            QuestionKey::Deny => self.answer(false, cx),
            QuestionKey::Allow => self.answer(true, cx),
            QuestionKey::Ignored => {}
        }
    }

    /// The left button went down on *Allow*. A press that activates the window counts not.
    fn allow_pressed(&mut self, event: &MouseDownEvent, window: &Window, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        let active = window.is_window_active() && !event.first_mouse;
        self.guard.borrow_mut().allow_pressed(now, active);
    }

    /// Assistive technology carried out *Allow*.
    fn allow_activated(&mut self, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        let counts = self.guard.borrow_mut().allow_activated(now);
        if counts {
            self.answer(true, cx);
        }
    }

    /// The left button came up on *Allow* after going down there.
    fn allow_clicked(&mut self, cx: &mut Context<Self>) {
        let counts = self.guard.borrow_mut().allow_clicked();
        if counts {
            self.answer(true, cx);
        }
    }
}

/// Colours of the bar (the shell's palette).
mod color {
    pub const PANEL: u32 = 0x2a2a3c;
    pub const BORDER: u32 = 0xf9e2af;
    pub const TEXT: u32 = 0xcdd6f4;
    pub const MUTED: u32 = 0xa6adc8;
    pub const BOX: u32 = 0x11111b;
    pub const FOCUSED: u32 = 0x89b4fa;
}

/// The most the framed text takes, in logical pixels: a long text is cut, not the output.
const TEXT_MAX_HEIGHT: f32 = 48.;

fn button(id: &'static str, label: &'static str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .accessibility_id(id)
        .debug_selector(|| id.to_owned())
        .role(Role::Button)
        .aria_label(label)
        .px_2()
        .rounded_sm()
        .border_1()
        .border_color(rgb(color::MUTED))
        .child(label)
}

impl Render for ClipboardBar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let name = format!("Clipboard question. {}", self.headline);
        // Where the bar is painted: a new place or size starts the grace time again (the
        // first one is the bar appearing).
        let watch = {
            let (guard, painted) = (Rc::clone(&self.guard), Rc::clone(&self.painted));
            canvas(
                move |bounds, _window, cx| {
                    if painted.get() != Some(bounds) {
                        painted.set(Some(bounds));
                        guard.borrow_mut().changed(cx.background_executor().now());
                    }
                },
                |_, _, _, _| {},
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full()
        };
        let deny = button(bar_id::DENY, "Deny")
            .on_click(cx.listener(|bar, _, _, cx| bar.answer(false, cx)));
        let this = cx.weak_entity();
        let allow = button(bar_id::ALLOW, "Allow once for this kernel session (Alt+A)")
            .aria_keyshortcuts("Alt+A")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|bar, event: &MouseDownEvent, window, cx| {
                    bar.allow_pressed(event, window, cx);
                }),
            )
            .on_click(cx.listener(|bar, _, _, cx| bar.allow_clicked(cx)))
            // Assistive technology's default action: its own path, so that it never depends
            // on a pointer press.
            .on_a11y_action(AccessibleAction::Click, move |_, _, cx| {
                this.update(cx, |bar, cx| bar.allow_activated(cx)).ok();
            });
        div()
            .id(bar_id::BAR)
            .accessibility_id(bar_id::BAR)
            .debug_selector(|| bar_id::BAR.to_owned())
            .role(Role::Alert)
            .aria_label(name)
            .aria_description(DESCRIPTION)
            .track_focus(&self.focus)
            .key_context(CONTEXT)
            .on_key_down(cx.listener(|bar, event: &KeyDownEvent, _, cx| bar.key_down(event, cx)))
            .on_modifiers_changed(cx.listener(|bar, event: &ModifiersChangedEvent, _, _| {
                bar.guard.borrow_mut().modifiers_changed(bits(&event.modifiers));
            }))
            // A click never moves the keyboard focus, to the bar or behind it; the buttons
            // still take their clicks. What is behind takes no click, only scrolling.
            .capture_any_mouse_down(|_, window, _| window.prevent_default())
            .block_mouse_except_scroll()
            .relative()
            .flex()
            .flex_col()
            .gap_1()
            .p_2()
            .bg(rgb(color::PANEL))
            .border_1()
            .border_color(rgb(color::BORDER))
            .focus(|style| style.border_color(rgb(color::FOCUSED)))
            .text_color(rgb(color::TEXT))
            .child(watch)
            .child(
                div()
                    .id(bar_id::HEADLINE)
                    .accessibility_id(bar_id::HEADLINE)
                    .debug_selector(|| bar_id::HEADLINE.to_owned())
                    .role(Role::Label)
                    .aria_value(self.headline.clone())
                    .font_weight(FontWeight::BOLD)
                    .child(self.headline.clone()),
            )
            .child(
                div()
                    .id(bar_id::TEXT)
                    .accessibility_id(bar_id::TEXT)
                    .debug_selector(|| bar_id::TEXT.to_owned())
                    .role(Role::Label)
                    .aria_value(SharedString::from(format!("{TEXT_LABEL}: {}", self.preview)))
                    .flex()
                    .flex_col()
                    .border_1()
                    .border_color(rgb(color::MUTED))
                    .rounded_sm()
                    .child(div().px_1().text_xs().text_color(rgb(color::MUTED)).child(TEXT_LABEL))
                    .child(
                        div()
                            .px_1()
                            .max_h(px(TEXT_MAX_HEIGHT))
                            .overflow_hidden()
                            .bg(rgb(color::BOX))
                            .font(self.font.clone())
                            .child(self.preview.clone()),
                    ),
            )
            .child(div().flex().flex_wrap().gap_2().child(deny).child(allow))
    }
}

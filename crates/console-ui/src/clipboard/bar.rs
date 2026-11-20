//! The clipboard question as a bar in the pane of the kernel session's notebook (spec §12.2,
//! §8.5): non-modal, never focused by itself, answered by a click, or from the keyboard once a
//! user moved the focus to it on purpose ([`super::KeyGuard`]).

use console_domain::ids::KernelSessionId;
use gpui::{
    App, Context, EventEmitter, FocusHandle, Focusable, Font, FontWeight, KeyDownEvent,
    ModifiersChangedEvent, Role, SharedString, Subscription, Window, div, prelude::*, rgb,
};

use super::{KeyGuard, QuestionKey, modifier};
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
    guard: KeyGuard,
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
    /// ([`super::preview`]). It takes no focus.
    #[must_use]
    pub fn new(
        kernel: KernelSessionId,
        headline: String,
        preview: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        let subscriptions = vec![
            cx.on_focus(&focus, window, |bar, window, cx| {
                bar.guard.focused(cx.background_executor().now(), bits(&window.modifiers()));
            }),
            cx.on_blur(&focus, window, |bar, _, _| bar.guard.blurred()),
        ];
        Self {
            kernel,
            headline,
            preview,
            font: default_terminal_font(cx),
            focus,
            guard: KeyGuard::default(),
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

    /// A newer write of the same kernel session asks instead.
    pub fn set_text(&mut self, headline: String, preview: String, cx: &mut Context<Self>) {
        if self.headline != headline || self.preview != preview {
            self.headline = headline;
            self.preview = preview;
            cx.notify();
        }
    }

    fn answer(&mut self, allow: bool, cx: &mut Context<Self>) {
        cx.emit(ClipboardAnswer { kernel: self.kernel, allow });
    }

    /// Every key on the focused bar is the bar's; only a deliberate one answers.
    fn key_down(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        cx.stop_propagation();
        let now = cx.background_executor().now();
        let modifiers = bits(&event.keystroke.modifiers);
        // A key that reaches the bar before its focus listener ran (the focus moved within
        // this frame) answers nothing and starts the grace time.
        if !self.guard.is_focused() {
            self.guard.focused(now, modifiers);
            return;
        }
        match self.guard.key(&event.keystroke.key, modifiers, event.is_held, now) {
            QuestionKey::Deny => self.answer(false, cx),
            QuestionKey::Allow => self.answer(true, cx),
            QuestionKey::Ignored => {}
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
        let deny = button(bar_id::DENY, "Deny")
            .on_click(cx.listener(|bar, _, _, cx| bar.answer(false, cx)));
        let allow = button(bar_id::ALLOW, "Allow once for this kernel session (Alt+A)")
            .aria_keyshortcuts("Alt+A")
            .on_click(cx.listener(|bar, _, _, cx| bar.answer(true, cx)));
        div()
            .id(bar_id::BAR)
            .accessibility_id(bar_id::BAR)
            .debug_selector(|| bar_id::BAR.to_owned())
            .role(Role::Alert)
            .aria_label(name)
            .aria_description("Enter or Escape denies; Alt+A allows")
            .track_focus(&self.focus)
            .key_context(CONTEXT)
            .on_key_down(cx.listener(|bar, event: &KeyDownEvent, _, cx| bar.key_down(event, cx)))
            .on_modifiers_changed(cx.listener(|bar, event: &ModifiersChangedEvent, _, _| {
                bar.guard.modifiers_changed(bits(&event.modifiers));
            }))
            .flex_none()
            .flex()
            .flex_col()
            .gap_1()
            .p_2()
            .bg(rgb(color::PANEL))
            .border_1()
            .border_color(rgb(color::BORDER))
            .focus(|style| style.border_color(rgb(color::FOCUSED)))
            .text_color(rgb(color::TEXT))
            .child(
                div()
                    .id(bar_id::HEADLINE)
                    .accessibility_id(bar_id::HEADLINE)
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
                            .bg(rgb(color::BOX))
                            .font(self.font.clone())
                            .overflow_hidden()
                            .child(self.preview.clone()),
                    ),
            )
            .child(div().flex().flex_wrap().gap_2().child(deny).child(allow))
    }
}

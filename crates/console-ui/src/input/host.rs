//! The operating system whose GPUI backend produced an event, and what that backend does with
//! a key press nobody handled (spec §7.4 "Platform-specific input requirements").

use gpui::{KeyDownEvent, Keystroke};

/// The operating system whose GPUI backend reports the events (spec §7.4).
///
/// The translation in this module is pure and takes the host as a parameter, so the rules of
/// all three platforms are tested on any one of them. Only [`HostOs::current`] looks at the
/// build target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostOs {
    /// Windows: `gpui_windows` (Win32 messages, IMM32).
    Windows,
    /// macOS: `gpui_macos` (AppKit, `NSTextInputClient`).
    MacOs,
    /// Linux and the other Unix targets: `gpui_linux` (X11 with XIM, Wayland with text-input).
    Linux,
}

impl HostOs {
    /// The host this binary was built for.
    #[must_use]
    pub const fn current() -> Self {
        // GPUI glue: the backend is chosen by build target, so the host is too.
        if cfg!(target_os = "windows") {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else {
            Self::Linux
        }
    }

    /// True when the backend hands `keystroke.key_char` to the window's input handler
    /// (`InputHandler::replace_text_in_range`) after a key-down that no listener stopped.
    ///
    /// This is the other half of the one-source-of-text rule (see the module documentation):
    /// a key whose text the platform will deliver must not also be sent from the key path.
    ///
    /// Read from the pinned backends:
    /// * Windows (`gpui_windows/src/platform.rs:1205-1212`, `events.rs:470-477`): an unhandled
    ///   `WM_KEYDOWN` is passed to `TranslateMessage`, and the resulting `WM_CHAR` reaches the
    ///   input handler. Alt without Control makes the message `WM_SYSKEYDOWN`, whose
    ///   `WM_SYSCHAR` GPUI drops; Control+Alt (AltGr) stays `WM_KEYDOWN`.
    /// * macOS (`gpui_macos/src/window.rs:2807-2840`, `events.rs:457-467`): the event goes to
    ///   the input context, which calls `insertText:`. `key_char` exists only without Control,
    ///   Command, and Function.
    /// * Linux (`gpui_linux/src/linux/x11/window.rs:1208-1221`, `wayland/window.rs:1596-1606`):
    ///   only when no modifier other than Shift is held.
    #[must_use]
    pub fn delivers_text(self, keystroke: &Keystroke) -> bool {
        if !is_printable(keystroke.key_char.as_deref()) {
            return false;
        }
        let m = &keystroke.modifiers;
        match self {
            Self::Windows => !m.platform && (!m.alt || m.control),
            Self::MacOs => !m.control && !m.platform && !m.function,
            Self::Linux => !m.control && !m.alt && !m.platform && !m.function,
        }
    }

    /// True when `event` is a dead key: the layout swallowed it and waits for the base letter.
    ///
    /// Only Windows can tell, and only for a dead key pressed without Control, Alt, or the
    /// Windows key: `gpui_windows/src/events.rs:1673-1675` sets `prefer_character_input` for
    /// every dead key, and line 1717 sets it for a key whose character depends on a held
    /// modifier, which is indistinguishable from a dead key on the AltGr layer. macOS and
    /// Linux report dead keys as marked text through the input handler instead.
    #[must_use]
    pub fn is_dead_key(self, event: &KeyDownEvent) -> bool {
        let m = &event.keystroke.modifiers;
        self == Self::Windows
            && event.prefer_character_input
            && event.keystroke.key_char.is_some()
            && !m.control
            && !m.alt
            && !m.platform
    }
}

/// C0 controls, DEL, and C1 controls: never text, in a key event or in committed input.
pub(crate) fn is_control(c: char) -> bool {
    matches!(c, '\u{0}'..='\u{1f}' | '\u{7f}'..='\u{9f}')
}

/// True when `text` is something a keyboard types: not empty and free of control characters.
/// (`gpui_macos` reports Enter as `"\n"` and Tab as `"\t"`; those are keys, not text.)
pub(crate) fn is_printable(text: Option<&str>) -> bool {
    text.is_some_and(|t| !t.is_empty() && !t.chars().any(is_control))
}

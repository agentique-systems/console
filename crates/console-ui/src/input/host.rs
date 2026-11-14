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

    /// True when a key-down that arrives *during a composition* shows that the input method is
    /// not composing any more: Escape, or a chord with a modifier that types nothing on this
    /// host. Without this exit a composition whose end was never reported would swallow every
    /// key until the next committed character.
    ///
    /// The input method sees keys before the key listeners do, so a key it wanted never gets
    /// here; what gets here was declined:
    /// * Windows: a key the IME processes is `VK_PROCESSKEY`, which `gpui_windows` cannot name
    ///   and drops (`events.rs:1566`, `keyboard.rs:162-166`). Escape, the Windows key, or
    ///   exactly one of Control and Alt end the composition. Control *and* Alt is AltGr, a
    ///   character-producing modifier, and does not.
    /// * macOS: with marked text every key goes to the input context first; a key it does
    ///   not handle comes back through `doCommandBySelector:` (`gpui_macos/src/window.rs:2774-2805`,
    ///   `3615-3632`). Escape, Control, or Command end the composition; Option types.
    /// * Linux: `gpui_linux` composes by itself and still sends the key-down of every key of
    ///   the sequence (`x11/client.rs:1163-1207`). A sequence that completes while Control is
    ///   held rewrites the key to the composed symbol and delivers no text (`x11/window.rs:1210`),
    ///   so nothing would ever end it. Escape, Control, Alt, or Super end the composition.
    #[must_use]
    pub fn ends_composition(self, keystroke: &Keystroke) -> bool {
        let m = &keystroke.modifiers;
        let chord = match self {
            Self::Windows => m.platform || (m.control != m.alt),
            Self::MacOs => m.control || m.platform,
            Self::Linux => m.control || m.alt || m.platform,
        };
        chord || keystroke.key == "escape"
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

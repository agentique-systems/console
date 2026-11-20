//! A program's clipboard writes (OSC 52) as the window handles them (spec §12.2; client
//! protocol 2.2, `docs/protocols/client.md` "Clipboard").
//!
//! The daemon decides; the window asks the user when the daemon asks it to, and is the only
//! one that ever touches the system clipboard (the daemon and the session hosts never do).
//!
//! * [`ClipboardPrompts`] keeps the client's rules, GPUI-free: per kernel session only the
//!   latest question; the clipboard is written only for a request without `ask`, which only
//!   the window that allowed (the kernel session's one writer) gets; never on a settlement and
//!   never on the window's own answer; questions wait for the user, the oldest first, and end
//!   with a settlement, an allowed write, their kernel session, or the connection.
//! * The question is a bar in the pane of the kernel session's notebook ([`bar`]). It never
//!   takes the keyboard focus: keys typed meanwhile go where they went. A keyboard user reaches
//!   it on purpose (F6, or the action *Answer clipboard question*), and even then
//!   [`KeyGuard`] lets no key answer that was held before, repeats, or comes within
//!   [`KEY_GRACE`] of the focus. Enter and Escape deny; only a click or Alt+A allows.
//! * The text is shown framed, in the terminal font, as text from the program ([`preview`]):
//!   plain, never interpreted, invisible and control characters made visible.

pub mod bar;

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use console_domain::clipboard::{ClipboardRequest, ClipboardWrite};
use console_domain::ids::KernelSessionId;
use console_protocol::client::ClipboardSettled;

use crate::daemon::{DaemonRequest, display_line};

/// The window's clipboard questions (see the module documentation).
#[derive(Debug, Default)]
pub struct ClipboardPrompts {
    /// Per kernel session, the latest question.
    latest: HashMap<KernelSessionId, ClipboardRequest>,
    /// Kernel sessions whose question waits for the user, the oldest first.
    asking: VecDeque<KernelSessionId>,
}

impl ClipboardPrompts {
    /// No question.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A `clipboard_request` arrived. Without `ask` it is the write to make now (this window
    /// is the kernel session's writer), and a question still open about the session is moot.
    /// With `ask` it opens the session's question, or replaces it with this newer one.
    pub fn request(&mut self, request: ClipboardRequest) -> Option<ClipboardWrite> {
        let kernel = request.kernel_session;
        if !request.ask {
            self.close(kernel);
            return Some(request.write);
        }
        if !self.asking.contains(&kernel) {
            self.asking.push_back(kernel);
        }
        self.latest.insert(kernel, request);
        None
    }

    /// A `clipboard_settled` arrived: the kernel session's question is closed, whoever
    /// answered. Nothing is written because of it.
    pub fn settled(&mut self, settled: &ClipboardSettled) {
        self.close(settled.kernel_session);
    }

    /// The oldest question waiting.
    #[must_use]
    pub fn question(&self) -> Option<&ClipboardRequest> {
        self.questions().next()
    }

    /// The questions waiting, the oldest first.
    pub fn questions(&self) -> impl Iterator<Item = &ClipboardRequest> {
        self.asking.iter().filter_map(|kernel| self.latest.get(kernel))
    }

    /// The user answered the question about `kernel`: it is no longer shown, and the answer
    /// goes to the daemon. Nothing is written now: after an allow the daemon sends this window
    /// the write as a request without `ask`.
    pub fn answered(&mut self, kernel: KernelSessionId, allow: bool) -> DaemonRequest {
        self.close(kernel);
        DaemonRequest::DecideClipboard { kernel, allow }
    }

    /// The kernel session ended: its question goes.
    pub fn kernel_ended(&mut self, kernel: KernelSessionId) {
        self.close(kernel);
    }

    /// The connection ended: every question is dropped (a later write asks again).
    pub fn disconnected(&mut self) {
        self.asking.clear();
        self.latest.clear();
    }

    fn close(&mut self, kernel: KernelSessionId) {
        self.asking.retain(|asking| *asking != kernel);
        self.latest.remove(&kernel);
    }
}

/// How long after the question gets the keyboard focus every key is ignored *(tunable)*.
pub const KEY_GRACE: Duration = Duration::from_millis(750);

/// Modifier keys, as bits: Alt, Control, Shift, Super (platform).
pub mod modifier {
    /// Alt.
    pub const ALT: u8 = 1;
    /// Control.
    pub const CONTROL: u8 = 1 << 1;
    /// Shift.
    pub const SHIFT: u8 = 1 << 2;
    /// Super, Command.
    pub const PLATFORM: u8 = 1 << 3;
}

/// What a key on the focused question answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuestionKey {
    /// Enter or Escape, alone.
    Deny,
    /// Alt+A, Alt alone held.
    Allow,
    /// Anything else, and any key the guard lets through no answer for.
    Ignored,
}

/// Which keys may answer the question while it has the keyboard focus (see the module
/// documentation). Time is the window's executor clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct KeyGuard {
    focused_at: Option<Instant>,
    /// Modifiers held when the focus came and not released since.
    stuck: u8,
}

impl KeyGuard {
    /// The question got the focus at `now`, with the modifiers `held` (bits of [`modifier`]).
    pub fn focused(&mut self, now: Instant, held: u8) {
        self.focused_at = Some(now);
        self.stuck = held;
    }

    /// Whether the question's focus is known ([`Self::focused`] since the last
    /// [`Self::blurred`]).
    #[must_use]
    pub fn is_focused(&self) -> bool {
        self.focused_at.is_some()
    }

    /// The question lost the focus.
    pub fn blurred(&mut self) {
        self.focused_at = None;
        self.stuck = 0;
    }

    /// The modifiers held now (bits of [`modifier`]): one released since the focus came is
    /// free again.
    pub fn modifiers_changed(&mut self, held: u8) {
        self.stuck &= held;
    }

    /// A key-down on the focused question: `key` is GPUI's name of the key, `modifiers` the
    /// bits of [`modifier`] held with it, `repeat` whether it is an automatic repeat (a key
    /// held, perhaps since before the focus). Nothing answers before the focus is known, within
    /// [`KEY_GRACE`] of it, on a repeat, or with a modifier held since before it.
    #[must_use]
    pub fn key(&self, key: &str, modifiers: u8, repeat: bool, now: Instant) -> QuestionKey {
        let Some(at) = self.focused_at else { return QuestionKey::Ignored };
        if repeat || now.saturating_duration_since(at) < KEY_GRACE || modifiers & self.stuck != 0 {
            return QuestionKey::Ignored;
        }
        match (key, modifiers) {
            ("enter" | "escape", 0) => QuestionKey::Deny,
            ("a", modifier::ALT) => QuestionKey::Allow,
            _ => QuestionKey::Ignored,
        }
    }
}

/// The question's sentence: in which notebook a program asks, and, when the window knows it,
/// which command was running then. It never says that the command asked: any program of the
/// kernel session may have.
#[must_use]
pub fn headline(notebook: &str, command: Option<&str>) -> String {
    let notebook = display_line(notebook, 60);
    match command.map(|command| display_line(command, 60)).filter(|c| !c.is_empty()) {
        Some(command) => format!(
            "A program in \u{201c}{notebook}\u{201d} (while \u{201c}{command}\u{201d} was \
             running) asks to copy text to the clipboard."
        ),
        None => {
            format!("A program in \u{201c}{notebook}\u{201d} asks to copy text to the clipboard.")
        }
    }
}

/// Characters of a clipboard write's text its question shows *(tunable)*.
pub const PREVIEW_CHARS: usize = 200;

/// The text of a clipboard write as its question shows it, inside a frame labelled as text
/// from the program, in the terminal font: its first [`PREVIEW_CHARS`] characters on one line,
/// line breaks as `⏎`, tabs as spaces, control, bidirectional, and zero-width characters as
/// visible marks such as `⟨U+202E⟩` ([`display_line`]), `…` when there is more; no quotes are
/// added. Empty text says that the clipboard is emptied.
#[must_use]
pub fn preview(text: &str) -> String {
    if text.is_empty() {
        return "(nothing: the clipboard is emptied)".to_owned();
    }
    let kept = || text.chars().filter(|c| *c != '\r');
    let mut shown: String =
        kept().take(PREVIEW_CHARS).map(|c| if c == '\n' { '⏎' } else { c }).collect();
    if kept().nth(PREVIEW_CHARS).is_some() {
        shown.push('…');
    }
    display_line(&shown, 2 * PREVIEW_CHARS)
}

#[cfg(test)]
mod tests {
    use console_domain::clipboard::ClipboardVerdict;
    use console_domain::ids::{RunId, SurfaceId};

    use super::*;

    fn request(kernel: KernelSessionId, text: &str, ask: bool) -> ClipboardRequest {
        ClipboardRequest {
            kernel_session: kernel,
            surface: SurfaceId::new(),
            write: ClipboardWrite {
                run: Some(RunId::new()),
                clipboard: true,
                primary: false,
                text: text.into(),
            },
            ask,
        }
    }

    fn settled(kernel: KernelSessionId, verdict: ClipboardVerdict) -> ClipboardSettled {
        ClipboardSettled { kernel_session: kernel, verdict }
    }

    /// Client.md "Clipboard": a question writes nothing, nor does the answer or the
    /// settlement; only a request without `ask` does, and it ends the session's question.
    #[test]
    fn only_a_request_without_ask_is_written() {
        let kernel = KernelSessionId::new();
        let mut prompts = ClipboardPrompts::new();
        assert_eq!(prompts.request(request(kernel, "a", true)), None, "asked: nothing");
        assert_eq!(prompts.question().map(|r| r.write.text.as_str()), Some("a"));
        let answer = prompts.answered(kernel, true);
        assert_eq!(answer, DaemonRequest::DecideClipboard { kernel, allow: true });
        assert!(prompts.question().is_none());
        prompts.settled(&settled(kernel, ClipboardVerdict::Allow));
        let write = prompts.request(request(kernel, "a", false)).map(|write| write.text);
        assert_eq!(write.as_deref(), Some("a"), "the writer gets the write it allowed");
        // An allowed write ends a question still open about the session (another window's).
        prompts.request(request(kernel, "b", true));
        assert!(prompts.question().is_some());
        assert!(prompts.request(request(kernel, "c", false)).is_some());
        assert!(prompts.question().is_none(), "moot");
    }

    /// Questions wait the oldest first, the latest per kernel session; a settlement, the end
    /// of the kernel session, and the end of the connection close them.
    #[test]
    fn settlements_kernel_ends_and_disconnects_close_questions() {
        let (first, second) = (KernelSessionId::new(), KernelSessionId::new());
        let mut prompts = ClipboardPrompts::new();
        prompts.request(request(first, "a", true));
        prompts.request(request(second, "b", true));
        prompts.request(request(first, "a2", true));
        assert_eq!(prompts.question().map(|r| r.write.text.as_str()), Some("a2"), "the latest");
        let waiting: Vec<_> = prompts.questions().map(|r| r.write.text.as_str()).collect();
        assert_eq!(waiting, ["a2", "b"], "one per kernel session, the oldest first");
        prompts.settled(&settled(first, ClipboardVerdict::Allow));
        assert_eq!(prompts.question().map(|r| r.kernel_session), Some(second), "the next");
        prompts.kernel_ended(second);
        assert!(prompts.question().is_none());
        prompts.request(request(first, "x", true));
        prompts.disconnected();
        assert!(prompts.question().is_none());
    }

    /// The question's keys: nothing answers within the grace time, on a repeat, or with a
    /// modifier held since before the focus; Enter and Escape deny; only Alt+A allows; Tab and
    /// every other key answer nothing.
    #[test]
    fn only_deliberate_keys_answer_and_only_alt_a_allows() {
        let start = Instant::now();
        let after = |ms: u64| start + Duration::from_millis(ms);
        let mut guard = KeyGuard::default();
        assert_eq!(guard.key("enter", 0, false, after(5_000)), QuestionKey::Ignored, "unfocused");
        guard.focused(start, 0);
        assert!(guard.is_focused());
        assert_eq!(guard.key("enter", 0, false, after(100)), QuestionKey::Ignored, "too soon");
        assert_eq!(guard.key("a", modifier::ALT, false, after(749)), QuestionKey::Ignored);
        assert_eq!(guard.key("enter", 0, true, after(1_000)), QuestionKey::Ignored, "a repeat");
        assert_eq!(guard.key("enter", 0, false, after(750)), QuestionKey::Deny);
        assert_eq!(guard.key("escape", 0, false, after(800)), QuestionKey::Deny);
        assert_eq!(guard.key("tab", 0, false, after(800)), QuestionKey::Ignored);
        assert_eq!(guard.key("a", 0, false, after(800)), QuestionKey::Ignored);
        assert_eq!(guard.key("space", 0, false, after(800)), QuestionKey::Ignored);
        let ctrl_alt = modifier::ALT | modifier::CONTROL;
        assert_eq!(guard.key("a", ctrl_alt, false, after(800)), QuestionKey::Ignored);
        assert_eq!(guard.key("enter", modifier::ALT, false, after(800)), QuestionKey::Ignored);
        assert_eq!(guard.key("a", modifier::ALT, false, after(800)), QuestionKey::Allow);

        // Alt held since before the focus: no Alt+A until Alt was released.
        guard.focused(start, modifier::ALT);
        assert_eq!(guard.key("a", modifier::ALT, false, after(2_000)), QuestionKey::Ignored);
        guard.modifiers_changed(0);
        assert_eq!(guard.key("a", modifier::ALT, false, after(2_000)), QuestionKey::Allow);
        guard.blurred();
        assert!(!guard.is_focused());
        assert_eq!(guard.key("escape", 0, false, after(3_000)), QuestionKey::Ignored);
    }

    /// The question names the notebook and, when known, the command that was running, never
    /// as the one that asked.
    #[test]
    fn the_headline_never_says_the_command_asked() {
        assert_eq!(
            headline("Shell", Some("ls -l")),
            "A program in \u{201c}Shell\u{201d} (while \u{201c}ls -l\u{201d} was running) asks \
             to copy text to the clipboard."
        );
        assert_eq!(
            headline("Shell", None),
            "A program in \u{201c}Shell\u{201d} asks to copy text to the clipboard."
        );
        assert!(headline("x\u{1b}[2J", Some("")).contains("x⟨U+001B⟩[2J"));
    }

    /// The preview: plain, bounded, every invisible or control character visible, no quotes.
    #[test]
    fn the_preview_shows_the_text_plainly() {
        let text =
            format!("line one\r\nline two \u{1b}]52\u{7}\u{202e}\u{200b}{}", "x".repeat(400));
        let shown = preview(&text);
        let start = "line one⏎line two ⟨U+001B⟩]52⟨U+0007⟩⟨U+202E⟩⟨U+200B⟩x";
        assert!(shown.starts_with(start), "{shown}");
        assert!(!shown.chars().any(char::is_control), "{shown:?}");
        assert!(!shown.contains('\u{201c}') && !shown.contains('\u{201d}'), "no quotes added");
        assert!(shown.ends_with('…'), "longer than the preview");
        assert!(shown.matches('x').count() < PREVIEW_CHARS);
        assert!(preview("").contains("emptied"));
    }
}

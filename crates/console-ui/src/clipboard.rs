//! A program's clipboard writes (OSC 52) as the window handles them (spec §12.2; client
//! protocol 2.2, `docs/protocols/client.md` "Clipboard").
//!
//! The daemon decides; the window asks the user when the daemon asks it to, and is the only
//! one that ever touches the system clipboard (the daemon and the session hosts never do).
//! [`ClipboardPrompts`] is GPUI-free and keeps the client's rules:
//!
//! * Per kernel session only the latest request is kept.
//! * The clipboard is written only for an allowed request (`ask` false), or on
//!   `clipboard_settled` with Allow, then with the latest request's text unless it was written
//!   already, never older text. Never on the user's own answer: the daemon's settlement follows
//!   it.
//! * A request with `ask` opens a question; every question waits for the user, the oldest first.
//!   A settlement closes its question, whoever answered.
//! * When the connection ends, every request and question is dropped: a later write asks again.
//!
//! The text is plain: it is written as it came and shown only through the prompt's preview
//! ([`crate::workbench::Dialog::clipboard`]), never interpreted.

use std::collections::{HashMap, VecDeque};

use console_domain::clipboard::{ClipboardRequest, ClipboardVerdict, ClipboardWrite};
use console_domain::ids::KernelSessionId;
use console_protocol::client::ClipboardSettled;

use crate::daemon::DaemonRequest;

/// The latest request of a kernel session, and whether its text was written.
#[derive(Debug, Clone)]
struct Latest {
    request: ClipboardRequest,
    written: bool,
}

/// The window's clipboard requests and questions (see the module documentation).
#[derive(Debug, Default)]
pub struct ClipboardPrompts {
    latest: HashMap<KernelSessionId, Latest>,
    /// Kernel sessions whose question waits for the user, the oldest first.
    asking: VecDeque<KernelSessionId>,
}

impl ClipboardPrompts {
    /// No request, no question.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A `clipboard_request` arrived. Returns the write to make now: an allowed request's.
    /// One that asks opens the kernel session's question (or updates it) and writes nothing.
    pub fn request(&mut self, request: ClipboardRequest) -> Option<ClipboardWrite> {
        let kernel = request.kernel_session;
        if request.ask {
            if !self.asking.contains(&kernel) {
                self.asking.push_back(kernel);
            }
            self.latest.insert(kernel, Latest { request, written: false });
            return None;
        }
        let write = request.write.clone();
        self.latest.insert(kernel, Latest { request, written: true });
        Some(write)
    }

    /// A `clipboard_settled` arrived: the kernel session's question is closed. With Allow the
    /// latest request's text is the write to make, unless it was written already.
    pub fn settled(&mut self, settled: &ClipboardSettled) -> Option<ClipboardWrite> {
        let kernel = settled.kernel_session;
        self.asking.retain(|asking| *asking != kernel);
        if settled.verdict != ClipboardVerdict::Allow {
            self.latest.remove(&kernel);
            return None;
        }
        let latest = self.latest.get_mut(&kernel)?;
        if latest.written {
            return None;
        }
        latest.written = true;
        Some(latest.request.write.clone())
    }

    /// The question to show: the oldest one waiting.
    #[must_use]
    pub fn question(&self) -> Option<&ClipboardRequest> {
        let kernel = self.asking.front()?;
        self.latest.get(kernel).map(|latest| &latest.request)
    }

    /// The user answered the question about `kernel`: it is no longer shown, and the answer
    /// goes to the daemon. Nothing is written now: the daemon's settlement says what is.
    pub fn answered(&mut self, kernel: KernelSessionId, allow: bool) -> DaemonRequest {
        self.asking.retain(|asking| *asking != kernel);
        DaemonRequest::DecideClipboard { kernel, allow }
    }

    /// The kernel session ended: its request and question go.
    pub fn kernel_ended(&mut self, kernel: KernelSessionId) {
        self.asking.retain(|asking| *asking != kernel);
        self.latest.remove(&kernel);
    }

    /// The connection ended: every request and question is dropped (a later write asks again).
    pub fn disconnected(&mut self) {
        self.asking.clear();
        self.latest.clear();
    }
}

#[cfg(test)]
mod tests {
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

    fn text(write: Option<ClipboardWrite>) -> Option<String> {
        write.map(|write| write.text)
    }

    /// Client.md "Clipboard": asked, nothing is written until the settlement; then the latest
    /// request's text, once; an allowed request is written at once.
    #[test]
    fn the_clipboard_is_written_only_for_an_allowed_request_or_an_allowing_settlement() {
        let kernel = KernelSessionId::new();
        let mut prompts = ClipboardPrompts::new();
        assert_eq!(prompts.request(request(kernel, "a", true)), None, "asked: nothing yet");
        assert_eq!(prompts.question().map(|r| r.write.text.as_str()), Some("a"));
        // The user's own answer writes nothing.
        let answer = prompts.answered(kernel, true);
        assert_eq!(answer, DaemonRequest::DecideClipboard { kernel, allow: true });
        assert!(prompts.question().is_none());
        assert_eq!(
            text(prompts.settled(&settled(kernel, ClipboardVerdict::Allow))),
            Some("a".into())
        );
        assert_eq!(prompts.settled(&settled(kernel, ClipboardVerdict::Allow)), None, "once");
        assert_eq!(text(prompts.request(request(kernel, "b", false))), Some("b".into()));
    }

    /// The daemon sends the held write before the settlement: the settlement writes nothing
    /// older after it.
    #[test]
    fn a_settlement_after_the_held_write_writes_nothing_older() {
        let kernel = KernelSessionId::new();
        let mut prompts = ClipboardPrompts::new();
        prompts.request(request(kernel, "a", true));
        assert_eq!(text(prompts.request(request(kernel, "c", false))), Some("c".into()));
        assert_eq!(prompts.settled(&settled(kernel, ClipboardVerdict::Allow)), None);
    }

    /// A deny drops the request; another client's answer closes this window's question; the
    /// end of the connection drops everything, and questions wait the oldest first.
    #[test]
    fn denials_other_answers_and_disconnects_close_questions() {
        let (first, second) = (KernelSessionId::new(), KernelSessionId::new());
        let mut prompts = ClipboardPrompts::new();
        prompts.request(request(first, "a", true));
        prompts.request(request(second, "b", true));
        prompts.request(request(first, "a2", true));
        assert_eq!(prompts.question().map(|r| r.write.text.as_str()), Some("a2"), "the latest");
        assert_eq!(prompts.settled(&settled(first, ClipboardVerdict::Deny)), None);
        assert_eq!(prompts.question().map(|r| r.kernel_session), Some(second), "the next");
        prompts.disconnected();
        assert!(prompts.question().is_none());
        assert_eq!(prompts.settled(&settled(second, ClipboardVerdict::Allow)), None);
        prompts.request(request(first, "x", true));
        prompts.kernel_ended(first);
        assert!(prompts.question().is_none());
    }
}

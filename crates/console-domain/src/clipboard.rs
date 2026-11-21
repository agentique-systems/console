//! OSC 52 clipboard writes (spec §5.6, §12.2): a program in a kernel session asks to set the
//! clipboard, and the daemon decides: by default it asks the user once per kernel session.
//! Reads are denied in the session host and never reach the daemon.
//!
//! The daemon is the one authority. The session host reports a write ([`ClipboardWrite`]) and
//! carries no decision of its own; the daemon keeps, per kernel session and in memory only, a
//! [`ClipboardSession`]: the verdict ([`ClipboardVerdict`]), at most one open question, and the
//! newest write since it opened (the question's own, or one that arrived after it). It decides from its own setting for the workspaces that show
//! the kernel session's surface ([`ClipboardPolicy::strictest`]) and the user's answer, passes a
//! write to clients ([`ClipboardRequest`]), which write the text or ask the user first, and
//! tells the session host the verdict. The text passes through and is never stored. A daemon
//! that restarts holds no verdict and asks again: intended, a verdict lives no longer than the
//! daemon's memory of it.

use crate::ids::{KernelSessionId, RunId, SurfaceId};
use crate::limits::MAX_CLIPBOARD_BYTES;

/// Why a clipboard write was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ClipboardError {
    /// The write names neither the clipboard nor the primary selection.
    #[error("the write names no selection")]
    NoSelection,
    /// The text is longer than [`MAX_CLIPBOARD_BYTES`].
    #[error("the text exceeds {MAX_CLIPBOARD_BYTES} bytes")]
    TooLong,
    /// The text contains NUL, which no platform clipboard keeps.
    #[error("the text contains NUL")]
    Nul,
}

/// A program's request to write the clipboard (OSC 52 with data, spec §5.6).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ClipboardWrite {
    /// The run in progress when the program asked; `None` outside a run (background output).
    pub run: Option<RunId>,
    /// Write the clipboard (OSC 52 selection `c`).
    pub clipboard: bool,
    /// Write the primary selection (OSC 52 selections `p` and `s`; a platform without one
    /// ignores it).
    pub primary: bool,
    /// The text, decoded from the program's base64 and made valid UTF-8 by the session host: at
    /// most [`MAX_CLIPBOARD_BYTES`], without NUL; empty clears the selections.
    pub text: String,
}

impl ClipboardWrite {
    /// Checks the write: at least one selection, the text's bound, no NUL. Other control
    /// characters stay: a paste removes them (spec §12.2 "Paste").
    pub fn validate(&self) -> Result<(), ClipboardError> {
        if !self.clipboard && !self.primary {
            return Err(ClipboardError::NoSelection);
        }
        if self.text.len() > MAX_CLIPBOARD_BYTES {
            return Err(ClipboardError::TooLong);
        }
        if self.text.contains('\0') {
            return Err(ClipboardError::Nul);
        }
        Ok(())
    }
}

/// The clipboard setting of a workspace (spec §12.2: "OSC 52 write requires the per-workspace
/// setting"). The daemon keeps it; nothing a session host or a program says changes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ClipboardPolicy {
    /// Ask the user once per kernel session (the default).
    #[default]
    Ask,
    /// Write without asking.
    Allow,
    /// Never write.
    Deny,
}

impl ClipboardPolicy {
    /// The policy for a surface shown in workspaces with `policies`: the strictest of them
    /// (Deny, then Ask, then Allow); the default, Ask, when it is shown in none.
    #[must_use]
    pub fn strictest(policies: impl IntoIterator<Item = ClipboardPolicy>) -> ClipboardPolicy {
        let rank = |policy: &ClipboardPolicy| match policy {
            ClipboardPolicy::Allow => 0,
            ClipboardPolicy::Ask => 1,
            ClipboardPolicy::Deny => 2,
        };
        policies.into_iter().max_by_key(rank).unwrap_or_default()
    }
}

/// The daemon's verdict on a kernel session's writes, as it tells the session host and clients.
/// On the wire an unknown value, and `UNSPECIFIED`, read as [`ClipboardVerdict::Undecided`]:
/// never as an allow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ClipboardVerdict {
    /// No verdict yet: the host may ask with one write.
    #[default]
    Undecided,
    /// Writes are passed to clients, which write them.
    Allow,
    /// Writes are dropped; the host reports none.
    Deny,
}

/// What the daemon does next for a kernel session's writes, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardAction {
    /// Send the write as allowed (`ask` false) to the kernel session's one writer (client.md
    /// "Clipboard": one writer per machine): the client that allowed, or under the setting Allow
    /// the longest-connected client of 2.2 or later subscribed to the surface's document when
    /// the write is delivered. Of a kernel session at most two such writes are on their way to
    /// it, a newer one replacing the one waiting.
    Deliver(ClipboardWrite),
    /// Ask: send the write with `ask` to every such client. The question is open until a client
    /// answers or every asked client is gone.
    Ask(ClipboardWrite),
    /// The question was answered: send `clipboard_settled` with this verdict to every client
    /// that was asked, so that each closes its prompt.
    Settle(ClipboardVerdict),
    /// Send the session host `clipboard_decision` with this verdict.
    TellHost(ClipboardVerdict),
}

/// The daemon's state for one kernel session's OSC 52 writes, in memory only, for the kernel
/// session's life: the verdict, at most one open question, and while it is open the newest write
/// since it opened. Every method returns what to do, in order.
///
/// Bounds: one question at a time; writes that arrive while it is open replace the one held
/// and are never asked about; with no client of 2.2 to ask, a write is dropped and the session
/// stays undecided (the host may ask with its next write), never denied for the session.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClipboardSession {
    verdict: ClipboardVerdict,
    asking: bool,
    /// While a question is open: the newest write since it opened, the question's own until a
    /// later one replaces it. An allow, by the user or by the setting, delivers it.
    held: Option<ClipboardWrite>,
    /// The verdict came from the setting (Allow or Deny), not from the user's answer.
    by_setting: bool,
}

impl ClipboardSession {
    /// No verdict, no question.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The verdict in effect.
    #[must_use]
    pub fn verdict(&self) -> ClipboardVerdict {
        self.verdict
    }

    /// Whether a question is open.
    #[must_use]
    pub fn asking(&self) -> bool {
        self.asking
    }

    /// A session host of host protocol 1.2 connected: it forgot any verdict and waits for this
    /// one ([`ClipboardVerdict::Undecided`] when there is none).
    #[must_use]
    pub fn host_connected(&self) -> Vec<ClipboardAction> {
        vec![ClipboardAction::TellHost(self.verdict)]
    }

    /// The host reported `write`. `policy` is the setting for the surface now
    /// ([`ClipboardPolicy::strictest`]); `can_ask` whether a client of 2.2 is subscribed to the
    /// surface's document.
    pub fn write(
        &mut self,
        policy: ClipboardPolicy,
        write: ClipboardWrite,
        can_ask: bool,
    ) -> Vec<ClipboardAction> {
        let mut actions = Vec::new();
        match (policy, self.verdict) {
            (ClipboardPolicy::Deny | ClipboardPolicy::Allow, _) => {
                // The setting decides, and settles an open question as an answer would.
                actions.extend(self.policy_changed(policy));
                if policy == ClipboardPolicy::Allow {
                    actions.push(ClipboardAction::Deliver(write));
                }
            }
            (ClipboardPolicy::Ask, ClipboardVerdict::Allow) => {
                actions.push(ClipboardAction::Deliver(write));
            }
            (ClipboardPolicy::Ask, ClipboardVerdict::Deny) => {}
            (ClipboardPolicy::Ask, ClipboardVerdict::Undecided) if self.asking => {
                self.held = Some(write);
            }
            (ClipboardPolicy::Ask, ClipboardVerdict::Undecided) if can_ask => {
                self.asking = true;
                self.held = Some(write.clone());
                actions.push(ClipboardAction::Ask(write));
            }
            (ClipboardPolicy::Ask, ClipboardVerdict::Undecided) => {
                // Nobody to ask: this write is dropped, and the host may ask with its next one.
                actions.push(ClipboardAction::TellHost(ClipboardVerdict::Undecided));
            }
        }
        actions
    }

    /// A client answered (`decide_clipboard`). Only an answer to the open question counts: the
    /// first one for the kernel session decides, and every other one is ignored, which a stale
    /// prompt answered after a reconnect, or after the question closed, therefore is (it can
    /// never make a write happen). Returns the verdict in effect and what to do: after an allow
    /// the newest of the question's write and the write held behind it is delivered first (so
    /// that no client writes older text after newer), then the asked clients are settled and the
    /// host is told. The daemon applies a change of the surface's setting first
    /// ([`ClipboardSession::policy_changed`]), so an answer never overrides a Deny that came
    /// meanwhile: that settled the question, and the answer finds none open.
    pub fn answer(&mut self, allow: bool) -> (ClipboardVerdict, Vec<ClipboardAction>) {
        if self.verdict != ClipboardVerdict::Undecided || !self.asking {
            return (self.verdict, Vec::new());
        }
        let verdict = if allow { ClipboardVerdict::Allow } else { ClipboardVerdict::Deny };
        let mut actions = Vec::new();
        let held = self.held.take();
        if let (ClipboardVerdict::Allow, Some(held)) = (verdict, held) {
            actions.push(ClipboardAction::Deliver(held));
        }
        actions.push(ClipboardAction::Settle(verdict));
        self.asking = false;
        self.by_setting = false;
        actions.extend(self.decide(verdict));
        (verdict, actions)
    }

    /// The clipboard setting for the surface changed (`policy` is the setting now,
    /// [`ClipboardPolicy::strictest`]): by client 2.3 `set_workspace_settings`, or by a layout
    /// transaction, view close or reopen, or workspace deletion that changed which workspaces
    /// show the surface. Allow and Deny decide: an open question is settled as an answer would
    /// settle it ("Settle on a setting change": after Allow the newest of the question's write
    /// and the one held behind it is delivered first, then the asked clients are settled), and
    /// the verdict becomes the setting's (the host is told when it changes). Ask keeps a verdict
    /// the user gave; a verdict that came from a setting goes back to undecided, so the next
    /// write asks.
    pub fn policy_changed(&mut self, policy: ClipboardPolicy) -> Vec<ClipboardAction> {
        let verdict = match policy {
            ClipboardPolicy::Ask => {
                if !self.by_setting {
                    return Vec::new();
                }
                self.by_setting = false;
                return self.decide(ClipboardVerdict::Undecided).into_iter().collect();
            }
            ClipboardPolicy::Allow => ClipboardVerdict::Allow,
            ClipboardPolicy::Deny => ClipboardVerdict::Deny,
        };
        let mut actions = Vec::new();
        if self.asking {
            let held = self.held.take();
            if let (ClipboardVerdict::Allow, Some(held)) = (verdict, held) {
                actions.push(ClipboardAction::Deliver(held));
            }
            actions.push(ClipboardAction::Settle(verdict));
            self.asking = false;
        }
        self.by_setting = true;
        actions.extend(self.decide(verdict));
        actions
    }

    /// Every client asked is gone without answering: the question closes, the held write is
    /// dropped, and the host may ask again with its next write.
    pub fn abandon(&mut self) -> Vec<ClipboardAction> {
        if !self.asking {
            return Vec::new();
        }
        self.close_question();
        vec![ClipboardAction::TellHost(ClipboardVerdict::Undecided)]
    }

    fn close_question(&mut self) {
        self.asking = false;
        self.held = None;
    }

    fn decide(&mut self, verdict: ClipboardVerdict) -> Option<ClipboardAction> {
        if self.verdict == verdict {
            return None;
        }
        self.verdict = verdict;
        Some(ClipboardAction::TellHost(verdict))
    }
}

/// A write as a client is told about it (client protocol 2.2).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ClipboardRequest {
    /// The kernel session whose program asked.
    pub kernel_session: KernelSessionId,
    /// Its surface.
    pub surface: SurfaceId,
    /// The write.
    pub write: ClipboardWrite,
    /// The daemon asks: the client asks the user and answers with the decision. Otherwise the
    /// write is allowed and the client writes the text.
    pub ask: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A write of `text` by one and the same run, so two writes of one text are equal.
    fn write(text: &str) -> ClipboardWrite {
        static RUN: std::sync::LazyLock<RunId> = std::sync::LazyLock::new(RunId::new);
        ClipboardWrite { run: Some(*RUN), clipboard: true, primary: false, text: text.into() }
    }

    #[test]
    fn writes_are_bounded_and_name_a_selection() {
        assert_eq!(write("copied\ttext\n").validate(), Ok(()));
        assert_eq!(write("").validate(), Ok(()), "clears the clipboard");
        assert_eq!(
            ClipboardWrite { primary: true, clipboard: false, ..write("x") }.validate(),
            Ok(())
        );
        let none = ClipboardWrite { clipboard: false, ..write("x") };
        assert_eq!(none.validate(), Err(ClipboardError::NoSelection));
        assert_eq!(write(&"x".repeat(MAX_CLIPBOARD_BYTES)).validate(), Ok(()));
        assert_eq!(
            write(&"x".repeat(MAX_CLIPBOARD_BYTES + 1)).validate(),
            Err(ClipboardError::TooLong)
        );
        assert_eq!(write("a\0b").validate(), Err(ClipboardError::Nul));
    }

    #[test]
    fn a_surface_in_several_workspaces_gets_the_strictest_policy() {
        use ClipboardPolicy::{Allow, Ask, Deny};
        assert_eq!(ClipboardPolicy::default(), Ask, "spec §12.2: ask once per kernel session");
        assert_eq!(ClipboardPolicy::strictest([]), Ask);
        assert_eq!(ClipboardPolicy::strictest([Allow]), Allow);
        assert_eq!(ClipboardPolicy::strictest([Allow, Ask, Allow]), Ask);
        assert_eq!(ClipboardPolicy::strictest([Allow, Deny, Ask]), Deny);
    }

    use ClipboardAction::{Ask, Deliver, Settle, TellHost};
    use ClipboardVerdict::{Allow, Deny, Undecided};

    #[test]
    fn one_question_one_held_write_and_the_first_answer_counts() {
        let ask = ClipboardPolicy::Ask;
        let mut session = ClipboardSession::new();
        assert_eq!(session.host_connected(), [TellHost(Undecided)]);
        assert_eq!(session.write(ask, write("a"), true), [Ask(write("a"))]);
        assert!(session.asking());
        // Writes while the question is open: one held, the newest; never asked about.
        assert_eq!(session.write(ask, write("b"), true), Vec::new());
        assert_eq!(session.write(ask, write("c"), true), Vec::new());
        // An allow: the held write first, then the asked clients, then the host.
        let (verdict, actions) = session.answer(true);
        assert_eq!(verdict, Allow);
        assert_eq!(actions, [Deliver(write("c")), Settle(Allow), TellHost(Allow)]);
        assert!(!session.asking());
        // The first answer counts.
        assert_eq!(session.answer(false), (Allow, Vec::new()));
        assert_eq!(session.write(ask, write("d"), false), [Deliver(write("d"))]);
        assert_eq!(session.host_connected(), [TellHost(Allow)], "on every connection");

        let mut session = ClipboardSession::new();
        session.write(ask, write("a"), true);
        session.write(ask, write("b"), true);
        assert_eq!(session.answer(false), (Deny, vec![Settle(Deny), TellHost(Deny)]));
        assert_eq!(session.write(ask, write("c"), true), Vec::new(), "denied: dropped");

        // With no write behind it, an allow delivers the question's own write.
        let mut session = ClipboardSession::new();
        session.write(ask, write("a"), true);
        let (verdict, actions) = session.answer(true);
        assert_eq!(
            (verdict, actions),
            (Allow, vec![Deliver(write("a")), Settle(Allow), TellHost(Allow)])
        );
    }

    #[test]
    fn an_answer_without_an_open_question_is_ignored() {
        // A stale prompt answered after a reconnect, or one answered after its question
        // closed, never makes a write happen.
        let ask = ClipboardPolicy::Ask;
        let mut session = ClipboardSession::new();
        assert_eq!(session.answer(true), (Undecided, Vec::new()), "nothing was asked");
        assert_eq!(session.write(ask, write("a"), false), [TellHost(Undecided)]);
        assert_eq!(session.answer(true), (Undecided, Vec::new()), "the question was dropped");
        session.write(ask, write("b"), true);
        session.write(ask, write("c"), true);
        session.abandon();
        assert_eq!(session.answer(true), (Undecided, Vec::new()), "the question closed");
        assert_eq!(session.verdict(), Undecided);
        // The next question is answered as usual.
        assert_eq!(session.write(ask, write("d"), true), [Ask(write("d"))]);
        assert_eq!(
            session.answer(true),
            (Allow, vec![Deliver(write("d")), Settle(Allow), TellHost(Allow)])
        );
    }

    #[test]
    fn with_nobody_to_ask_a_write_is_dropped_and_the_session_stays_undecided() {
        let ask = ClipboardPolicy::Ask;
        let mut session = ClipboardSession::new();
        assert_eq!(session.write(ask, write("a"), false), [TellHost(Undecided)]);
        assert_eq!(session.verdict(), Undecided, "no session-long deny");
        assert!(!session.asking());
        // The next write with a client attached asks.
        assert_eq!(session.write(ask, write("b"), true), [Ask(write("b"))]);
        // The asked client goes away: the question closes and the host may ask again.
        session.write(ask, write("c"), true);
        assert_eq!(session.abandon(), [TellHost(Undecided)]);
        assert_eq!(session.abandon(), Vec::new(), "nothing open");
        assert_eq!(session.write(ask, write("d"), true), [Ask(write("d"))]);
    }

    #[test]
    fn the_setting_decides_without_asking() {
        let mut session = ClipboardSession::new();
        let allow = ClipboardPolicy::Allow;
        assert_eq!(session.write(allow, write("a"), false), [TellHost(Allow), Deliver(write("a"))]);
        assert_eq!(session.write(allow, write("b"), false), [Deliver(write("b"))]);
        // The setting became Deny: dropped, and the host is told.
        let deny = ClipboardPolicy::Deny;
        assert_eq!(session.write(deny, write("c"), true), [TellHost(Deny)]);
        assert_eq!(session.write(deny, write("d"), true), Vec::new());
        // Deny settles an open question: the asked clients close their prompts.
        let mut session = ClipboardSession::new();
        session.write(ClipboardPolicy::Ask, write("a"), true);
        session.write(ClipboardPolicy::Ask, write("b"), true);
        assert_eq!(session.write(deny, write("c"), true), [Settle(Deny), TellHost(Deny)]);
        assert!(!session.asking());
        assert_eq!(session.answer(true), (Deny, Vec::new()), "the setting's verdict stands");
    }

    #[test]
    fn a_setting_change_settles_an_open_question() {
        // Client 2.3 "Settle on a setting change" (the M2-01 follow-up).
        let ask = ClipboardPolicy::Ask;
        let mut session = ClipboardSession::new();
        session.write(ask, write("a"), true);
        session.write(ask, write("b"), true);
        assert_eq!(
            session.policy_changed(ClipboardPolicy::Allow),
            [Deliver(write("b")), Settle(Allow), TellHost(Allow)]
        );
        assert!(!session.asking());
        assert_eq!(session.write(ClipboardPolicy::Allow, write("c"), true), [Deliver(write("c"))]);
        // Back to Ask: a verdict of the setting goes, so the next write asks again.
        assert_eq!(session.policy_changed(ask), [TellHost(Undecided)]);
        assert_eq!(session.write(ask, write("d"), true), [Ask(write("d"))]);
        assert_eq!(session.policy_changed(ClipboardPolicy::Deny), [Settle(Deny), TellHost(Deny)]);
        // A setting of Allow with only the question's own write: that write is delivered.
        let mut session = ClipboardSession::new();
        session.write(ask, write("q"), true);
        assert_eq!(
            session.policy_changed(ClipboardPolicy::Allow),
            [Deliver(write("q")), Settle(Allow), TellHost(Allow)]
        );
        // A Deny that came meanwhile (a layout change made the surface's setting Deny) settled
        // the question: a late allow finds none open and delivers nothing.
        let mut session = ClipboardSession::new();
        session.write(ask, write("q"), true);
        session.policy_changed(ClipboardPolicy::Deny);
        assert_eq!(session.answer(true), (Deny, Vec::new()));
        // A verdict the user gave stays when the setting goes back to Ask.
        let mut session = ClipboardSession::new();
        session.write(ask, write("a"), true);
        session.answer(false);
        assert_eq!(session.policy_changed(ask), Vec::new());
        assert_eq!(session.verdict(), Deny);
        // Without a question, nothing is settled; the host hears the new verdict.
        let mut session = ClipboardSession::new();
        assert_eq!(session.policy_changed(ClipboardPolicy::Deny), [TellHost(Deny)]);
        assert_eq!(session.policy_changed(ClipboardPolicy::Deny), Vec::new());
    }
}

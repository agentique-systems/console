//! OSC 52 clipboard writes (spec §5.6, §12.2): a program in a kernel session asks to set the
//! clipboard, and the clipboard policy decides: by default the user is asked once per kernel
//! session. Reads are denied in the session host and never reach the daemon.
//!
//! The session host reports a write ([`ClipboardWrite`]); the daemon decides its fate
//! ([`clipboard_fate`]) from the policy of the workspaces that show the kernel session's surface
//! ([`ClipboardPolicy::strictest`]) and the kernel session's decision, and passes the write to a
//! client ([`ClipboardRequest`]), which writes the text, or asks the user first. The text passes
//! through and is never stored.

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
/// setting").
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

/// What becomes of a write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClipboardFate {
    /// A client writes the text.
    Write,
    /// A client asks the user first; the answer becomes the kernel session's decision.
    Ask,
    /// Nothing is written.
    Drop,
}

/// The fate of a write under `policy`, given the kernel session's decision (`None`: none made
/// yet). Deny drops and Allow writes whatever was decided; Ask follows the decision, and asks
/// while there is none.
#[must_use]
pub fn clipboard_fate(policy: ClipboardPolicy, decision: Option<bool>) -> ClipboardFate {
    match (policy, decision) {
        (ClipboardPolicy::Deny, _) | (ClipboardPolicy::Ask, Some(false)) => ClipboardFate::Drop,
        (ClipboardPolicy::Allow, _) | (ClipboardPolicy::Ask, Some(true)) => ClipboardFate::Write,
        (ClipboardPolicy::Ask, None) => ClipboardFate::Ask,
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
    /// [`ClipboardFate::Ask`]: the client asks the user and answers with the decision. Otherwise
    /// the write is allowed and the client writes the text.
    pub ask: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(text: &str) -> ClipboardWrite {
        ClipboardWrite {
            run: Some(RunId::new()),
            clipboard: true,
            primary: false,
            text: text.into(),
        }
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
    fn the_policy_asks_once_per_kernel_session_by_default() {
        use ClipboardFate::{Ask, Drop, Write};
        use ClipboardPolicy::{Allow, Deny};
        let ask = ClipboardPolicy::default();
        assert_eq!(ask, ClipboardPolicy::Ask, "spec §12.2: default ask once per kernel session");
        assert_eq!(clipboard_fate(ask, None), Ask);
        assert_eq!(clipboard_fate(ask, Some(true)), Write);
        assert_eq!(clipboard_fate(ask, Some(false)), Drop);
        for decision in [None, Some(true), Some(false)] {
            assert_eq!(clipboard_fate(Allow, decision), Write);
            assert_eq!(clipboard_fate(Deny, decision), Drop);
        }
    }

    #[test]
    fn a_surface_in_several_workspaces_gets_the_strictest_policy() {
        use ClipboardPolicy::{Allow, Ask, Deny};
        assert_eq!(ClipboardPolicy::strictest([]), Ask);
        assert_eq!(ClipboardPolicy::strictest([Allow]), Allow);
        assert_eq!(ClipboardPolicy::strictest([Allow, Ask, Allow]), Ask);
        assert_eq!(ClipboardPolicy::strictest([Allow, Deny, Ask]), Deny);
    }
}

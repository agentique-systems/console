//! Inputs to segmentation (spec §5.3, §5.4; ADR-008, ADR-021).
//!
//! The VT adapter and the Block Session Controller turn a session's ordered byte stream into
//! [`SegInput`] values, one per event, in stream order (spec §5.3: "markers are applied at
//! their exact byte position"). Nothing here parses escape sequences.

/// One ordered input to segmentation (spec §5.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SegInput {
    /// `len` bytes of terminal output, in stream order, for whichever region is active.
    Output {
        /// Number of bytes. Zero-length outputs are accepted and route nothing.
        len: usize,
        /// Whether the cursor is at column 0 after these bytes. Used only to record that a
        /// block ended without a trailing newline (spec §5.5 item 3).
        cursor_at_line_start: bool,
        /// Whether these bytes wrote at least one character cell, as opposed to only moving
        /// the cursor, changing modes, or erasing. Used only to tell `clear` typed as a
        /// command from a redraw (ADR-021 §3): the bytes of the clear sequence itself, and
        /// the cursor and mode sequences a pseudoconsole adds around it, do not draw. Pass
        /// `true` when the adapter cannot tell.
        draws: bool,
    },
    /// A shell-integration marker at this exact position in the stream (spec §5.4).
    Marker(ShellMarker),
    /// The alternate screen was entered or left (DECSET/DECRST 1049, 1047, 47; spec §5.7).
    AltScreen {
        /// `true` on enter, `false` on leave.
        entered: bool,
    },
    /// A full clear: ED 2 (`scrollback: false`) or ED 3 (`scrollback: true`). Spec §5.4
    /// "NotIntegrated" and §5.5 item 4.
    Clear {
        /// `true` for ED 3 (clear scrollback), `false` for ED 2 (clear screen).
        scrollback: bool,
    },
    /// The session produced no output for the idle period (30 min, tunable; spec §5.4).
    /// The caller owns the timer. Only matters while not integrated.
    IdleTimeout,
    /// The child exited or the PTY was lost. Send it after the last output byte.
    SessionEnded,
}

/// A shell-integration marker (spec §5.4 "Standards used", ADR-008).
///
/// Markers are presentation-only (spec §5.4 rule 1): they can open and close blocks and set
/// display metadata, nothing else, so they are accepted from any source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellMarker {
    /// What the marker says.
    pub kind: MarkerKind,
    /// The `aid` ("application identifier") option of the semantic-prompts proposal:
    /// identifies the emitting shell, usually by its PID (spec §5.4 rule 3). `None` and the
    /// empty string both mean "absent". Markers that cannot carry an `aid` (OSC 7, OSC 9;9)
    /// arrive with `None`.
    pub aid: Option<String>,
    /// The channel: `true` only when the marker arrived on Console's injected channel
    /// together with the per-session nonce (OSC 7711, ADR-008; spec §5.4 rule 2). The nonce
    /// check itself happens upstream. The channel is part of the emitting shell's identity,
    /// and a marker with `verified: false` can never close, interrupt, evict, or relabel
    /// anything a verified shell created (ADR-021 §1).
    pub verified: bool,
}

impl ShellMarker {
    /// A marker without `aid`.
    #[must_use]
    pub fn new(kind: MarkerKind, verified: bool) -> Self {
        Self { kind, aid: None, verified }
    }

    /// The same marker with an `aid`.
    #[must_use]
    pub fn with_aid(mut self, aid: impl Into<String>) -> Self {
        self.aid = Some(aid.into());
        self
    }
}

/// The marker vocabulary segmentation understands (spec §5.4).
///
/// The semantic-prompts `133;N` ("new prompt, closing any open command of this `aid`") maps
/// to [`MarkerKind::PromptStart`]: a prompt start already closes a command that is missing
/// its end marker (spec §5.4 rule 4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkerKind {
    /// OSC 133 `A`: a prompt starts.
    PromptStart,
    /// OSC 133 `B`: the prompt text ended; the user's input starts.
    InputStart {
        /// Declares a *prompt-level* shell (ADR-021 §2): one that reports prompt boundaries
        /// but can never report an output start, such as cmd.exe, whose `PROMPT` string is
        /// Console's own. For such a shell this marker also starts the command: the Prompt
        /// block closes and a Command block opens whose output region holds the echoed
        /// command line and the output. `false` for every shell that sends `C`.
        prompt_level: bool,
    },
    /// OSC 133 `C`: the line was accepted; command output starts.
    OutputStart,
    /// OSC 133 `D[;exit]`: the command ended.
    CommandEnd {
        /// The exit code, if the marker carried one (`err=` takes precedence upstream).
        exit: Option<i32>,
    },
    /// The command line, from Console's verified channel or a shell that reports it.
    CommandLine {
        /// The text as received.
        text: String,
        /// The sender already cut the text short (ADR-008: long command lines are sent
        /// truncated with a flag).
        truncated: bool,
    },
    /// The shell's working directory (OSC 7, OSC 9;9, or the verified channel), already
    /// decoded to a path in the session's environment.
    Cwd(String),
}

/// Limits that keep hostile input from growing segmentation state (spec §5.4 rule 5, §13.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegLimits {
    /// Largest command-line or cwd payload kept, in bytes of UTF-8, after control characters
    /// are stripped. A longer command line is truncated at a character boundary and flagged
    /// as lossy; a longer cwd is dropped, because a truncated path is a different path.
    /// Default 4 KiB (spec §5.4 rule 5, tunable).
    pub max_payload_bytes: usize,
    /// Largest number of shell contexts tracked at once, which is also the deepest block
    /// nesting segmentation creates. At the bound a further shell replaces the innermost
    /// context of its own channel instead of nesting deeper; an unverified shell never
    /// replaces a verified one (ADR-021 §1). Values below 1 act as 1. Default 8.
    pub max_nesting_depth: usize,
    /// Longest `aid` accepted, in bytes. A marker with a longer `aid` is ignored with a
    /// diagnostic. Default 64.
    pub max_aid_bytes: usize,
}

impl SegLimits {
    /// Default payload limit: 4 KiB (spec §5.4 rule 5).
    pub const DEFAULT_MAX_PAYLOAD_BYTES: usize = 4096;
    /// Default bound on tracked shell contexts and on nesting depth.
    pub const DEFAULT_MAX_NESTING_DEPTH: usize = 8;
    /// Default bound on the length of an `aid`.
    pub const DEFAULT_MAX_AID_BYTES: usize = 64;
}

impl Default for SegLimits {
    fn default() -> Self {
        Self {
            max_payload_bytes: Self::DEFAULT_MAX_PAYLOAD_BYTES,
            max_nesting_depth: Self::DEFAULT_MAX_NESTING_DEPTH,
            max_aid_bytes: Self::DEFAULT_MAX_AID_BYTES,
        }
    }
}

//! Inputs to segmentation (spec §5.3, §5.4).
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

/// A shell-integration marker (spec §5.4 "Standards used").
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
    /// `true` only when the marker arrived on Console's injected channel together with the
    /// per-session nonce (spec §5.4 rule 2; OSC 7711 in ADR-008). The nonce check itself
    /// happens upstream. The flag is also part of the emitting shell's identity: markers
    /// with the same `aid` on different channels belong to different shells.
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
    InputStart,
    /// OSC 133 `C`: the line was accepted; command output starts.
    OutputStart,
    /// OSC 133 `D[;exit]`: the command ended.
    CommandEnd {
        /// The exit code, if the marker carried one (`err=` takes precedence upstream).
        exit: Option<i32>,
    },
    /// The exact command line, from Console's private OSC or a shell that reports it.
    CommandLine(String),
    /// The shell's working directory (OSC 7, OSC 9;9, or Console's private OSC), already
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
    /// Largest number of shell contexts tracked at once (one per distinct `aid`), which is
    /// also the deepest block nesting segmentation creates. When a further shell appears, it
    /// replaces the innermost context instead of nesting deeper. Values below 1 act as 1.
    /// Default 8.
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

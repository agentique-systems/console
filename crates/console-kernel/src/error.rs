//! Error types of the kernel integration.

/// A kernel channel message or an in-band marker that cannot be decoded. The text is never
/// part of the error: it may be command text (spec §14.3: command text is not logged).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MessageError {
    /// The line is longer than [`crate::message::MAX_LINE`].
    #[error("the message is longer than the limit")]
    TooLong,
    /// The line is empty or its first word is not a known message.
    #[error("unknown message")]
    Unknown,
    /// A field is missing.
    #[error("a field is missing")]
    MissingField,
    /// A field that should be a number, an id, a token, or a keyword is not.
    #[error("a field is malformed")]
    BadField,
    /// A text field does not start with `=`.
    #[error("a text field lacks its prefix")]
    NotText,
    /// A `%` that is not followed by two hex digits.
    #[error("a percent escape is malformed")]
    BadEscape,
    /// Text with a NUL character: no shell can hold it, so it cannot be sent.
    #[error("the text contains a NUL character")]
    Nul,
}

/// The kernel integration cannot be prepared.
#[derive(Debug, thiserror::Error)]
pub enum KernelError {
    /// The operating system's random source failed.
    #[error("the system random source failed: {0}")]
    Random(getrandom::Error),
    /// The program is not a shell this crate has an integration for at the level asked (on
    /// this host).
    #[error("no integration for this program at the level asked")]
    UnsupportedShell,
    /// An argument of the launch spec would replace the kernel loop or keep the shell from
    /// drawing its prompt (a command or script to run, or an option the bootstrap cannot
    /// honour); the session must run at another level.
    #[error("the argument {0:?} cannot be combined with the kernel bootstrap")]
    UnsupportedArgument(String),
    /// The launch spec is for an execution environment this bootstrap does not cover (WSL2
    /// kernels are started by the WSL agent, spec §6.10).
    #[error("this bootstrap is for host sessions only")]
    UnsupportedEnvironment,
    /// The launch spec asks for Raw level (spec §4.2): no integration.
    #[error("the launch spec asks for Raw level")]
    RawLevel,
    /// A Full-level plan needs the kernel channel's pipe ends, and the request has none.
    #[error("a Full-level plan needs the kernel channel")]
    NoChannel,
}

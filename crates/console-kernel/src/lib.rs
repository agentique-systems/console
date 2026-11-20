//! Kernel integration (spec §4, §14.1 `console-kernel`): the kernel channel messages, the
//! in-band run markers, single-use tokens, and the bootstrap plan with the integration script
//! of each shell.
//!
//! A Full-level kernel (spec §4.2) is the user's own shell with a **kernel loop** in place of
//! its interactive read step (spec §4.4): the loop waits for the next [`HostMessage::Run`] on
//! the **kernel channel**, a private pair of anonymous pipes the shell inherits (spec §4.3;
//! `console_pty::Pty::spawn_inheriting`), and executes its text as if the user had typed it.
//! The run's start and end are written into the terminal output as [`Marker`]s carrying the
//! run's single-use [`Token`], so that the session host finds them at their exact byte
//! position (spec §4.5).
//!
//! * [`message`]: the messages and their line encoding (version `k0`), [`codec`] the field
//!   encoding every shell can read and write without another program.
//! * [`marker`]: the in-band markers, and the prompt markers of Prompt level (spec §4.2,
//!   §4.9: no token, unverified).
//! * [`token`]: single-use tokens.
//! * [`bootstrap`]: how to start each shell with its integration ([`ShellKind`]): the kernel
//!   loop at Full level, or the prompt markers at Prompt level (cmd.exe, Git Bash).
//!
//! The crate does no I/O. The session engine creates the channel, writes the plan's files,
//! starts the process, and scans the markers (`console-terminal` owns the production scanner).

pub mod bootstrap;
pub mod codec;
mod error;
pub mod marker;
pub mod message;
mod shell;
pub mod token;

pub use bootstrap::{BootstrapPlan, BootstrapRequest, ChannelNames, PlanFile, PromptMarkers, plan};
pub use error::{KernelError, MessageError};
pub use marker::Marker;
pub use message::{Completeness, HostMessage, LineReader, ShellMessage};
pub use shell::ShellKind;
pub use token::Token;

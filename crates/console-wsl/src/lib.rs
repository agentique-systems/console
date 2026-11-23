//! WSL2 kernel sessions: the logic shared by the session host and `console-wsl-agent` (spec
//! §6.10, §13.4, D-12; ADR-116).
//!
//! - [`protocol`]: protocol A-1 between a session host and its agent, over the standard streams
//!   of `wsl.exe` (spec §7.1): framing, messages, bounds, and credit-based flow control.
//! - [`install`]: the checksum-verified install and start of the agent inside a distribution,
//!   and the fallback's arguments (spec §6.10).
//! - [`path`], [`uri`], [`quote`]: explicit path translation between Windows and a
//!   distribution, `file://` URI resolution, and shell quoting (spec §13.4).
//! - [`distro`]: distribution names.
//!
//! Nothing in this crate starts a process or reads the system: `console_pty::wsl` runs the
//! commands and speaks A-1 for the session host, and `console-wsl-agent` speaks it inside the
//! distribution. The only target-dependent item is [`uri::HostPathStyle::NATIVE`].

pub mod distro;
pub mod install;
pub mod path;
pub mod protocol;
pub mod uri;

/// Shell quoting (spec §11.3, §13.4), kept in `console-domain` so that the window, which reaches
/// WSL2 only through the daemon, quotes with the same rules.
pub use console_domain::quote;

pub use distro::{DistroNameError, validate_distro_name};
pub use install::{
    AgentArch, AgentBinary, CheckOutcome, CheckReader, FallbackReason, PlanError, WslTarget,
};
pub use path::{DistroMounts, PathError, translate, windows_to_wsl, wsl_to_windows};
pub use quote::{QuoteError, ShellQuoting, quote_for_shell};
pub use uri::{HostPathStyle, resolve_file_uri, resolve_file_uri_as};

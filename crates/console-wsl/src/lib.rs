//! Daemon side of WSL2 sessions (spec §6.8, §11.3, §12: `console-wsl`).
//!
//! One of the adapter crates that may contain OS-specific code (spec §11.1 rule 4). On hosts
//! other than Windows the discovery functions report that WSL is not available.
//!
//! This crate holds everything of the WSL2 design that is pure logic and needs no running
//! distribution:
//!
//! - [`path`], [`uri`], [`quote`]: explicit path translation between Windows and a distribution,
//!   `file://` URI resolution, and shell quoting (spec §11.3, Scenario O);
//! - [`channel`], [`flow`]: the framed channel between the daemon and `console-wsl-host`, with
//!   its per-session flow-control window (spec §6.8, §6.4);
//! - [`install`]: the checksum-verified install-and-launch plan for the host binary
//!   (spec §6.8, §13.1, §6.7).
//!
//! Nothing in this crate starts a process or reads the system. [`install::CommandSpec`]
//! describes commands; a later work package runs them, and passes in what the operating system
//! reports (the Windows system directory). The only target-dependent items are
//! [`uri::HostPathStyle::NATIVE`] and the no-console-window flag in
//! [`install::CommandSpec::to_command`].

pub mod channel;
pub mod distro;
pub mod flow;
pub mod install;
pub mod path;
pub mod quote;
pub mod uri;

pub use channel::{
    ChannelSession, ErrorScope, HostChannelError, HostCodec, HostErrorCode, HostEvent, HostMessage,
    HostSignal, Nonce, RawBytes, Ready, Spawn, TermSize, TranslateDirection,
};
pub use distro::{DistroNameError, validate_distro_name};
pub use flow::{FlowError, FlowReceiver, FlowWindow};
pub use install::{
    CommandSpec, FallbackReason, HostArch, HostBinary, HostGate, InstallPlan, PlanError, PlanNext,
    PlanStep, Probe, StdinSpec, StepResult, Verified, VerifyError, WslTarget, check_install,
    check_probe, check_refused_start, install_plan, launch_command, parse_arch, parse_probe,
    probe_command, sha256,
};
pub use path::{DistroMounts, PathError, translate, windows_to_wsl, wsl_to_windows};
pub use quote::{QuoteError, ShellQuoting, quote_for_shell};
pub use uri::{HostPathStyle, resolve_file_uri, resolve_file_uri_as};

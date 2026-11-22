//! `console-wsl-agent`: the WSL2 agent (spec §6.1, §6.10, D-12; ADR-116).
//!
//! A session host on Windows starts it inside a distribution with
//! `wsl.exe --distribution <name> --exec <agent path>`, after it verified the installed copy
//! against the checksum of the agent it ships. The agent then speaks protocol A-1
//! (`console_wsl::protocol`) on its standard streams, and nothing else:
//!
//! 1. It refuses to run as root (effective user ID 0) and says so (`Refused`).
//! 2. It reads its user, home, and default shell from `/etc/passwd`, prepares a private
//!    directory for the kernel's integration files and the CROP socket, creates the kernel
//!    channel's two pipes, and sends `Hello`.
//! 3. On `Spawn` it writes the files, starts the kernel in a new Linux pseudoterminal with its
//!    own session and process group (`console_pty`), and relays: terminal bytes and kernel
//!    channel bytes both ways, credited per stream; resize; interrupt, terminate, and kill
//!    (spec §6.7, WSL2 row); the exit status; producer connections to the CROP socket after
//!    their token; path translations through `wslpath`.
//! 4. When its standard input ends (the host closed it, `wsl.exe` was ended, or the host is
//!    gone) it kills the kernel's process group, removes its directory, and exits.
//!
//! Emulation, marker scanning, and key encoding stay in the session host (spec §6.10). The
//! agent keeps no durable state, and nothing listens except the CROP socket in the user's
//! `0700` directory (ADR-115).

#[cfg(target_os = "linux")]
mod crop;
#[cfg(target_os = "linux")]
mod passwd;
#[cfg(target_os = "linux")]
mod runtime;
#[cfg(target_os = "linux")]
mod serve;
#[cfg(target_os = "linux")]
mod translate;

#[cfg(target_os = "linux")]
fn main() {
    std::process::exit(serve::run());
}

/// The agent runs inside a Linux distribution only; this build exists so that the workspace
/// builds on every platform (spec §13.1 rule 3).
#[cfg(not(target_os = "linux"))]
fn main() {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "console-wsl-agent runs inside a WSL2 distribution");
    std::process::exit(2);
}

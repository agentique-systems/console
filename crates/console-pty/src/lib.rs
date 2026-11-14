//! Pseudoterminal adapter (spec §12: `console-pty`).
//!
//! ConPTY (pinned side-by-side build, spec §5.3 and ADR-015) plus a Job Object per session
//! on Windows; a POSIX PTY with its own session/process group on Linux and macOS
//! (spec §6.6). OS-specific code is allowed here (spec §11.1 rule 4).

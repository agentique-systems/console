//! Daemon side of WSL2 sessions (spec §6.8, §11.3, §12: `console-wsl`).
//!
//! One of the adapter crates that may contain OS-specific code (spec §11.1 rule 4). On hosts
//! other than Windows the discovery functions report that WSL is not available.

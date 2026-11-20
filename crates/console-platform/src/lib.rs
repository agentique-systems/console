//! OS adapters for Console (spec §12: `console-platform`).
//!
//! This is one of the few crates allowed to contain `cfg(windows)` / `cfg(unix)` code
//! (spec §11.1 rule 4). Everything above it is platform-neutral. Every adapter lands with
//! Windows, Linux, and macOS implementations in the same change (spec §11.1 rule 3).
//!
//! * [`ipc`] — the per-user local endpoint: named pipes on Windows, Unix sockets elsewhere.
//! * [`dirs`] — per-platform config, data, log, and runtime locations (spec §10.1).
//! * [`instance`] — one daemon per user per release channel (spec §6.7).
//! * [`procenv`] — the environment sessions are spawned with (spec §6.7).
//! * [`profiles`] — which shells exist on this machine (spec §10.5).
//! * [`spawn`] — starting the daemon detached from its launcher (spec §6.7).
//! * [`registry`] — where session hosts register, so a restarted daemon finds them (spec §6.3).
//! * [`fs`] — atomic publish, user-only permissions, transient-error retries (spec §10.1).
//! * [`boot`] — when the operating system started (spec §10.4).
//! * [`localfs`] — directories readable without reaching beyond this machine (spec §4.8).
//! * [`builds`] — versioned build directories, held in use while programs run from them and
//!   collected when unused (spec §6.8).

pub mod boot;
pub mod builds;
pub mod control;
pub mod dirs;
pub mod fs;
pub mod instance;
pub mod ipc;
pub mod localfs;
pub mod procenv;
pub mod process;
pub mod profiles;
pub mod registry;
pub mod spawn;

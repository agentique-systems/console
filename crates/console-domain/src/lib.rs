//! Console domain model (spec §2).
//!
//! The vocabulary shared by every other crate: stable identifiers, execution environments and
//! environment-tagged paths, and the entities of the notebook with their invariants. This crate
//! performs no I/O, reads no clock, has no GPUI dependency, and contains no platform-specific
//! code (spec §14.2, §13.1 rule 3).
//!
//! * [`ids`] — UUIDv7 identifier newtypes (§2.4).
//! * [`env`] — execution environments and environment-tagged paths (§2.5, §13.4).
//! * [`kernel`] — kernel levels, launch specs, profiles, the kernel session lifecycle (§4.2, §6.6).
//! * [`document`] — documents, cells, and the snapshot-plus-deltas sync model (§2.3, §7.4).
//! * [`run`] — runs, their statuses and marks (§2.5, §3.4, §3.6).
//! * [`batch`] — run batches: run all, run from here, run selection (§3.6).
//! * [`output`] — logical output lines with styles and hyperlinks, output sizes (§7.4, §10.3).
//! * [`item`] — typed output items and their assets (§9.1, §9.5).
//! * [`screen`] — live screens (§3.5, §7.4).
//! * [`input`] — input events for live runs (§4.6, §5.5).
//! * [`clipboard`] — OSC 52 clipboard writes and the clipboard policy (§5.6, §12.2).
//! * [`completion`] — completion requests, items, and replies for the input editor (§3.3, §4.8).
//! * [`history`] — Console's command history and its queries (§3.3, §4.8).
//! * [`search`] — search within output: queries, matches, their order and pages (§3.8, §10.5).
//! * [`workspace`] — workspaces, views, layouts, surfaces, lifecycle rules (§2.2, §3.9, §3.10).
//! * [`limits`] — size limits (§12.2, §10.3).
//! * [`time`] — timestamps.
//! * [`exit`] — how a child process ended, as a pseudo-terminal reports it (§6.3, §6.6).
//!
//! `env::LaunchSpec` and the crate-root re-exports are not part of the spec §2 model; new code
//! does not use them.

pub mod batch;
pub mod clipboard;
pub mod completion;
pub mod document;
pub mod env;
pub mod exit;
pub mod history;
pub mod ids;
pub mod input;
pub mod item;
pub mod kernel;
pub mod limits;
pub mod output;
pub mod quote;
pub mod run;
pub mod screen;
pub mod search;
pub mod time;
pub mod workspace;

pub use env::{EnvPath, ExecEnv, LaunchSpec};
pub use exit::ExitStatus;
pub use ids::{DocumentId, IdError, PaneId, SurfaceId, ViewId, WorkspaceId};
pub use time::Timestamp;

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
//! * [`run`] — runs and their statuses (§2.5, §3.4, §3.6).
//! * [`output`] — logical output lines with styles and hyperlinks, output sizes (§7.4, §10.3).
//! * [`screen`] — live screens (§3.5, §7.4).
//! * [`input`] — input events for live runs (§4.6, §5.5).
//! * [`completion`] — completion requests, items, and replies for the input editor (§3.3, §4.8).
//! * [`history`] — Console's command history and its queries (§3.3, §4.8).
//! * [`workspace`] — workspaces, views, layouts, surfaces, lifecycle rules (§2.2, §3.9, §3.10).
//! * [`limits`] — size limits (§12.2, §10.3).
//! * [`time`] — timestamps.
//!
//! The modules `block`, `layout`, `model`, and `session`, `env::LaunchSpec`, and the crate-root
//! re-exports are not part of the spec §2 model; new code does not use them.

pub mod block;
pub mod completion;
pub mod document;
pub mod env;
pub mod history;
pub mod ids;
pub mod input;
pub mod kernel;
pub mod layout;
pub mod limits;
pub mod model;
pub mod output;
pub mod run;
pub mod screen;
pub mod session;
pub mod time;
pub mod workspace;

pub use block::{
    BlockEnvelope, BlockKind, BlockLifecycle, CommandMeta, CommandStatus, ContentOrigin, ExitInfo,
    Timestamp, Trust,
};
pub use env::{EnvPath, ExecEnv, LaunchSpec};
pub use ids::{
    BlockId, DocumentId, IdError, PaneId, ResourceId, SurfaceId, TerminalSessionId, ViewId,
    WorkspaceId,
};
pub use layout::{Axis, Edge, LayoutError, LayoutNode, Pane, Rect, ScrollAnchor};
pub use model::{
    CloseViewImpact, ResourceBinding, ResourceKind, Surface, SurfaceKind, View, ViewEditError,
    Workspace, close_view_impact, placements,
};
pub use session::{ExitStatus, SessionEvent, SessionState, TransitionError};

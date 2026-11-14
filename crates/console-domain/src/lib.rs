//! Console domain model (spec §3).
//!
//! This crate holds the vocabulary shared by every other crate: stable identifiers,
//! execution environments and environment-tagged paths, launch specs, and the session
//! state machine. It performs no I/O, has no GPUI dependency, and contains no
//! `cfg(target_os)`-gated logic (spec §11.1 rule 4, §12).

pub mod block;
pub mod env;
pub mod ids;
pub mod layout;
pub mod model;
pub mod session;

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

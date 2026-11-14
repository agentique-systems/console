//! GPUI frontend for Console (spec §7, §12: `console-ui`).
//!
//! GPUI entities are projections of daemon state. This crate talks to the daemon only
//! through `console-protocol`; it never touches PTYs or VT-library internals, and dropping
//! an entity or closing a window never terminates a resource (spec §4.5).

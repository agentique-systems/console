//! VT state adapter (spec §12: `console-terminal`).
//!
//! Hides the selected VT library (ADR-011) behind Console's own types so it can be
//! replaced. UI crates never see VT-library internals (spec §12).

//! Presentation models for the block timeline (spec §5.6, §7.2, §12: `console-render`).
//!
//! Everything here is pure and GPUI-free so it can be tested and benchmarked without a
//! window: the height index, viewport virtualization, scroll anchoring, and follow mode.
//! GPUI painting lives in `console-ui`.

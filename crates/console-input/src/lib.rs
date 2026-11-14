//! Terminal input encoding (spec §7.4, §5.7, §13.2 "Paste").
//!
//! Pure functions from platform-neutral input events and the session's current modes to the
//! bytes written to the PTY. No GPUI, no I/O, no `cfg(target_os)` logic.

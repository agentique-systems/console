//! Shell integration (spec §5.4, ADR-008, §12: `console-shell`).
//!
//! Integration scripts per shell, the launch plan that injects them without touching user
//! files, and the nonce-authenticated OSC 7711 channel. Scripts are per shell, not per OS
//! (spec §11.1 rule 5); this crate has no `cfg(target_os)` logic.

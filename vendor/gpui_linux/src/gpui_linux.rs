#![cfg(any(target_os = "linux", target_os = "freebsd"))]
mod linux;

pub use linux::{current_platform, linux_platform};
#[cfg(any(feature = "wayland", feature = "x11"))]
pub use linux::{
    HELD_ALT_GRAPH, HELD_ALT_LEFT, HELD_ALT_RIGHT, HELD_CONTROL_LEFT, HELD_CONTROL_RIGHT,
    HELD_SHIFT_LEFT, HELD_SHIFT_RIGHT, HELD_SUPER_LEFT, HELD_SUPER_RIGHT, KeyMessage,
    current_key_message,
};

//! The abstract per-user local endpoint (spec §6.5 "Transport", §6.7).
//!
//! Console's IPC runs over one abstract *local endpoint* with a native implementation per
//! OS (`console-platform::ipc`): a named pipe on Windows, a Unix domain socket on Linux
//! and macOS. Every implementation MUST give the same guarantees:
//!
//! * **user-private** — only the owning user (and SYSTEM on Windows) can open it;
//! * **peer-authenticated** — the daemon verifies the peer's UID / token SID and rejects
//!   mismatches before reading any frame;
//! * **ordered and stream-oriented** — bytes arrive exactly once, in order;
//! * **squat-resistant** — another process cannot pre-create the endpoint name.
//!
//! An endpoint is addressed by its release [`Channel`] alone. The platform layer derives
//! the native name from the channel and the current user, e.g.
//! `\\.\pipe\console-<channel>-<user SID hash>` or `$XDG_RUNTIME_DIR/console/<channel>.sock`.

use std::fmt;
use std::str::FromStr;

/// Longest allowed channel name, in bytes.
pub const MAX_CHANNEL_LEN: usize = 32;

/// A release channel. Exactly one daemon runs per user per channel (spec §6.7).
///
/// `stable` and `preview` are the shipping channels; `dev` is for foreground debugging
/// (spec §11.4). Tests use a unique custom channel each, so they never touch an installed
/// Console's sessions or each other.
///
/// A channel name is 1–32 characters of `a-z`, `0-9`, and `-`, starting with a letter or
/// digit. That alphabet is safe inside both pipe names and file names on every platform.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Channel(String);

/// A string that is not a valid channel name.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ChannelError {
    /// The name was empty.
    #[error("channel name is empty")]
    Empty,
    /// The name was longer than [`MAX_CHANNEL_LEN`].
    #[error("channel name is {0} bytes; the limit is {MAX_CHANNEL_LEN}")]
    TooLong(usize),
    /// The name contained a character outside `a-z`, `0-9`, `-`, or started with `-`.
    #[error("channel name may contain only a-z, 0-9 and '-', and must not start with '-'")]
    InvalidCharacter,
}

impl Channel {
    /// The stable release channel.
    #[must_use]
    pub fn stable() -> Self {
        Self("stable".to_owned())
    }

    /// The preview release channel.
    #[must_use]
    pub fn preview() -> Self {
        Self("preview".to_owned())
    }

    /// The development channel (`consoled --foreground --channel dev`, spec §11.4).
    #[must_use]
    pub fn dev() -> Self {
        Self("dev".to_owned())
    }

    /// Validates and wraps a channel name.
    pub fn new(name: impl Into<String>) -> Result<Self, ChannelError> {
        let name = name.into();
        if name.is_empty() {
            return Err(ChannelError::Empty);
        }
        if name.len() > MAX_CHANNEL_LEN {
            return Err(ChannelError::TooLong(name.len()));
        }
        let valid = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
        if name.starts_with('-') || !name.bytes().all(valid) {
            return Err(ChannelError::InvalidCharacter);
        }
        Ok(Self(name))
    }

    /// The channel name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Channel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for Channel {
    type Err = ChannelError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn well_known_channels_are_valid_names() {
        for channel in [Channel::stable(), Channel::preview(), Channel::dev()] {
            assert_eq!(Channel::new(channel.as_str()), Ok(channel));
        }
    }

    #[test]
    fn stable_and_preview_are_distinct() {
        // Spec §6.7: stable and preview use separate endpoints.
        assert_ne!(Channel::stable(), Channel::preview());
    }

    #[test]
    fn accepts_test_style_names() {
        assert_eq!(Channel::new("t-01j9z3k7").unwrap().as_str(), "t-01j9z3k7");
        assert!(Channel::new("a".repeat(MAX_CHANNEL_LEN)).is_ok());
    }

    #[test]
    fn rejects_bad_names() {
        assert_eq!(Channel::new(""), Err(ChannelError::Empty));
        assert_eq!(Channel::new("a".repeat(33)), Err(ChannelError::TooLong(33)));
        for bad in ["-dev", "Dev", "a b", "a\\b", "a/b", "a.b", "..", "a_b", "dév", "a\0"] {
            assert_eq!(Channel::new(bad), Err(ChannelError::InvalidCharacter), "{bad:?}");
        }
    }

    #[test]
    fn parses_and_displays() {
        let channel: Channel = "preview".parse().unwrap();
        assert_eq!(channel.to_string(), "preview");
    }

    proptest! {
        /// A channel name ends up inside a pipe name and a socket file name. Whatever the
        /// input, an accepted name must not be able to escape either.
        #[test]
        fn accepted_names_are_path_safe(name in ".{0,40}") {
            if let Ok(channel) = Channel::new(name.clone()) {
                let s = channel.as_str();
                prop_assert!(!s.is_empty() && s.len() <= MAX_CHANNEL_LEN);
                prop_assert!(s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'));
                prop_assert!(!s.starts_with('-'));
            }
        }
    }
}

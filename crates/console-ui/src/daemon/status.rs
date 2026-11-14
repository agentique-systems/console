//! The connection status and the text it is shown as (spec §4.1, §7.5, §13.2).
//!
//! Everything a window says about its daemon is plain text: the status is never a colour
//! alone (spec §7.5), and the same string is drawn and given to assistive technology.
//!
//! Some of that text comes from outside this process: the daemon's version string, the
//! message of an error it sent, the text of an operating-system error. Spec §13.2 treats such
//! strings as data. They are shown through [`display_line`]: one line, bounded in columns and
//! bytes, with control characters, bidirectional controls and other invisible characters
//! replaced by visible marks. Nothing in them is interpreted.

use crate::blocks::{TRUNCATION_MARK, display_command};

use super::toy::ToyState;

/// Columns of the daemon's version string that are shown.
pub const VERSION_MAX_COLS: usize = 40;
/// Columns of an error text that are shown in the status line.
pub const ERROR_MAX_COLS: usize = 160;
/// Columns of the explanation of an incompatible daemon that are shown.
pub const DETAIL_MAX_COLS: usize = 240;

/// Bytes of a text that are looked at. Every limit above is far below it, so what lies behind
/// it could not be shown anyway.
const SCAN_BYTES: usize = 4096;

/// What a window shows when the daemon it started could not be detached from the program that
/// started the window (spec §6.7; `console_client::SpawnMethod::InsideJob`).
pub const INSIDE_JOB_WARNING: &str = "Warning: the daemon runs inside the job of the program \
    that started Console and stops, with everything it runs, when that program closes.";

/// Text from outside this process as one line of at most `max_cols` terminal columns
/// (spec §13.2: "sanitised, length-limited, never interpreted").
///
/// The work is done by [`display_command`], which the block chrome uses for command text:
/// invisible and control characters become marks such as `⟨U+202E⟩`, a line that is too long
/// ends with `…`, and a line is bounded in bytes as well as in columns. Only the first line is
/// shown; if more follows, the line ends with `…` too. The function is idempotent, so a text
/// that was bounded when it was stored can be bounded again when it is shown.
#[must_use]
pub fn display_line(text: &str, max_cols: usize) -> String {
    let mut end = text.len().min(SCAN_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let window = &text[..end];
    let (first, rest) = window.split_once('\n').unwrap_or((window, ""));
    let more = end < text.len() || !rest.trim_end_matches('\n').is_empty();

    let mut line = String::with_capacity(first.len() + TRUNCATION_MARK.len());
    line.push_str(first);
    if more {
        line.push_str(TRUNCATION_MARK);
    }
    display_command(&line, 1, max_cols).lines.into_iter().next().unwrap_or_default()
}

/// The GUI's view of its connection to the daemon, shown in the status bar (spec §4.1).
///
/// The status is always shown as text ([`DaemonStatus::label`]), never by colour alone
/// (spec §7.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonStatus {
    /// The window was started without a daemon connection (`console --no-daemon`). Nothing
    /// connects, and nothing ever will.
    Offline,
    /// The first connection of this window is being made; nothing has failed yet.
    ///
    /// `attempt` counts from 1. The connection worker reports every failed attempt as
    /// [`DaemonStatus::Reconnecting`], which carries the error, so it only ever uses 1 here.
    Connecting {
        /// The number of the attempt in progress, from 1.
        attempt: u32,
    },
    /// Connected: the handshake is complete (spec §6.5).
    Connected {
        /// The daemon's version string, from its `HelloAck`. Untrusted text.
        version: String,
        /// The daemon's process ID.
        pid: u32,
    },
    /// Not connected: an attempt failed or the connection was lost. The next attempt is being
    /// made or waited for (see [`reconnect_delay`](super::reconnect_delay)).
    Reconnecting {
        /// How many attempts in a row have failed, from 1.
        attempt: u32,
        /// Why the last attempt failed or the connection ended. May quote the daemon or the
        /// operating system: untrusted text.
        last_error: String,
    },
    /// A daemon answers, but it speaks no protocol version this window speaks (spec §6.5
    /// "Handshake", §6.7 "Version skew"). The worker looks again only rarely.
    Incompatible {
        /// Which side is older, as far as that is known, and the versions involved.
        detail: String,
    },
}

impl DaemonStatus {
    /// The status after a completed handshake. The version string is bounded here, so that the
    /// stored status is small whatever the daemon sent.
    #[must_use]
    pub fn connected(version: &str, pid: u32) -> Self {
        Self::Connected { version: display_line(version, VERSION_MAX_COLS), pid }
    }

    /// The status after failure number `attempt` in a row. The error text is bounded here.
    #[must_use]
    pub fn reconnecting(attempt: u32, last_error: &str) -> Self {
        Self::Reconnecting { attempt, last_error: display_line(last_error, ERROR_MAX_COLS) }
    }

    /// The status for a daemon without a common protocol version. The detail is bounded here.
    #[must_use]
    pub fn incompatible(detail: &str) -> Self {
        Self::Incompatible { detail: display_line(detail, DETAIL_MAX_COLS) }
    }

    /// Whether requests can be sent right now.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        matches!(self, Self::Connected { .. })
    }

    /// The text shown in the status bar and announced by assistive technology (spec §7.5).
    ///
    /// Every string that may come from the daemon passes through [`display_line`] here as
    /// well, whoever built the status: the label never contains a control character and is
    /// bounded in size.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Offline => "Daemon: offline".to_owned(),
            Self::Connecting { attempt: 0 | 1 } => "Daemon: connecting".to_owned(),
            Self::Connecting { attempt } => format!("Daemon: connecting (attempt {attempt})"),
            Self::Connected { version, pid } => {
                let version = display_line(version, VERSION_MAX_COLS);
                if version.is_empty() {
                    format!("Daemon: connected (version unknown, PID {pid})")
                } else {
                    format!("Daemon: connected (version {version}, PID {pid})")
                }
            }
            Self::Reconnecting { attempt, last_error } => {
                let error = display_line(last_error, ERROR_MAX_COLS);
                if error.is_empty() {
                    format!("Daemon: disconnected, reconnecting (attempt {attempt})")
                } else {
                    format!("Daemon: disconnected, reconnecting (attempt {attempt}): {error}")
                }
            }
            Self::Incompatible { detail } => {
                format!("Daemon: incompatible. {}", display_line(detail, DETAIL_MAX_COLS))
            }
        }
    }
}

/// The text shown for the toy resource: its value and sequence number (spec §6.5).
///
/// While the window is not connected, the last value it saw is marked as such: a copy of
/// daemon state is never shown as if it were live (spec §7.1).
#[must_use]
pub fn toy_label(status: &DaemonStatus, toy: Option<&ToyState>) -> String {
    match toy {
        None => "Toy resource: none".to_owned(),
        Some(toy) if status.is_connected() => {
            format!("Toy resource: value {}, sequence {}", toy.value, toy.seq)
        }
        Some(toy) => {
            format!("Toy resource: value {}, sequence {} (last known)", toy.value, toy.seq)
        }
    }
}

#[cfg(test)]
mod tests {
    use console_domain::ResourceId;
    use unicode_width::UnicodeWidthStr;

    use super::*;

    #[test]
    fn every_state_has_its_own_text() {
        let labels = [
            DaemonStatus::Offline.label(),
            DaemonStatus::Connecting { attempt: 1 }.label(),
            DaemonStatus::connected("0.1.0", 4242).label(),
            DaemonStatus::reconnecting(3, "the daemon closed the connection").label(),
            DaemonStatus::incompatible("The daemon is older than this window.").label(),
        ];
        assert_eq!(
            labels,
            [
                "Daemon: offline",
                "Daemon: connecting",
                "Daemon: connected (version 0.1.0, PID 4242)",
                "Daemon: disconnected, reconnecting (attempt 3): the daemon closed the connection",
                "Daemon: incompatible. The daemon is older than this window.",
            ]
        );
        // No state is told apart from another by anything but its text (spec §7.5).
        let unique: std::collections::BTreeSet<&String> = labels.iter().collect();
        assert_eq!(unique.len(), labels.len());
    }

    #[test]
    fn missing_details_are_said_not_left_blank() {
        assert_eq!(
            DaemonStatus::connected("", 7).label(),
            "Daemon: connected (version unknown, PID 7)"
        );
        assert_eq!(
            DaemonStatus::reconnecting(1, "").label(),
            "Daemon: disconnected, reconnecting (attempt 1)"
        );
        assert_eq!(
            DaemonStatus::Connecting { attempt: 4 }.label(),
            "Daemon: connecting (attempt 4)"
        );
    }

    #[test]
    fn only_a_completed_handshake_counts_as_connected() {
        assert!(DaemonStatus::connected("1", 1).is_connected());
        for status in [
            DaemonStatus::Offline,
            DaemonStatus::Connecting { attempt: 1 },
            DaemonStatus::reconnecting(1, "x"),
            DaemonStatus::incompatible("x"),
        ] {
            assert!(!status.is_connected(), "{status:?}");
        }
    }

    /// Spec §13.2: strings from the daemon are data. An escape sequence, a line break that
    /// would forge a second status, and a bidirectional override all end up visible and inert.
    #[test]
    fn strings_from_the_daemon_are_sanitised() {
        let hostile = "1.0\u{1b}[31m\u{202e}evil\r\nDaemon: connected (version 9, PID 1)";
        // Built by hand, as a connector that does not bound its strings would.
        let statuses = [
            DaemonStatus::Connected { version: hostile.to_owned(), pid: 1 },
            DaemonStatus::Reconnecting { attempt: 1, last_error: hostile.to_owned() },
            DaemonStatus::Incompatible { detail: hostile.to_owned() },
            DaemonStatus::connected(hostile, 1),
            DaemonStatus::reconnecting(1, hostile),
            DaemonStatus::incompatible(hostile),
        ];
        for status in statuses {
            let label = status.label();
            assert!(!label.chars().any(char::is_control), "{label:?}");
            assert!(!label.contains('\u{202e}'), "{label:?}");
            assert!(label.contains("⟨U+001B⟩[31m⟨U+202E⟩evil"), "{label:?}");
            assert!(!label.contains("PID 1)") || matches!(status, DaemonStatus::Connected { .. }));
            assert_eq!(label.lines().count(), 1, "{label:?}");
        }
    }

    #[test]
    fn strings_from_the_daemon_are_bounded() {
        let huge = "v".repeat(4 << 20);
        let stored = DaemonStatus::connected(&huge, 1);
        let DaemonStatus::Connected { version, .. } = &stored else { panic!("not connected") };
        assert_eq!(version.width(), VERSION_MAX_COLS);
        assert!(version.ends_with(TRUNCATION_MARK));

        let by_hand = [
            DaemonStatus::Connected { version: huge.clone(), pid: 1 },
            DaemonStatus::Reconnecting { attempt: 1, last_error: huge.clone() },
            DaemonStatus::Incompatible { detail: huge.clone() },
        ];
        for status in by_hand {
            let label = status.label();
            assert!(label.width() <= DETAIL_MAX_COLS + 64, "{} columns", label.width());
            assert!(label.ends_with(TRUNCATION_MARK) || label.ends_with(", PID 1)"), "{label:?}");
        }

        // Wide characters and stacked marks are bounded in bytes as well as in columns.
        let heavy = format!("e{}", "\u{301}".repeat(7)).repeat(100_000);
        let label = DaemonStatus::reconnecting(1, &heavy).label();
        assert!(label.len() <= 2048, "{} bytes", label.len());
    }

    #[test]
    fn display_line_shows_one_line_and_says_when_there_is_more() {
        assert_eq!(display_line("plain text", 80), "plain text");
        assert_eq!(display_line("", 80), "");
        assert_eq!(display_line("first\nsecond", 80), "first…");
        assert_eq!(display_line("first\n", 80), "first", "a final line feed is not more text");
        assert_eq!(display_line("\nsecond", 80), "…");
        assert_eq!(display_line("abcdefgh", 5), "abcd…");
        assert_eq!(display_line("abcde", 5), "abcde");
        assert_eq!(display_line("abcde\nmore", 5), "abcd…", "the mark stays inside the limit");
        assert_eq!(display_line("a\tb", 80), "a   b");
        // A text longer than what is looked at is cut and marked, at a character boundary.
        let long = "日".repeat(SCAN_BYTES);
        let shown = display_line(&long, usize::MAX);
        assert!(shown.ends_with(TRUNCATION_MARK));
        assert!(shown.len() <= SCAN_BYTES + TRUNCATION_MARK.len());
    }

    #[test]
    fn display_line_is_idempotent() {
        let texts = [
            "plain",
            "first\nsecond",
            "a\u{1b}[31m\u{202e}b",
            "abcdefghijklmnopqrstuvwxyz",
            "日本語の文字列",
            "tab\there",
            "",
        ];
        for text in texts {
            for max_cols in [0, 1, 5, 12, 80] {
                let once = display_line(text, max_cols);
                assert_eq!(display_line(&once, max_cols), once, "{text:?} at {max_cols}");
                assert!(once.width() <= max_cols, "{text:?} at {max_cols}: {once:?}");
            }
        }
    }

    #[test]
    fn the_toy_text_shows_value_and_sequence_number() {
        let toy = ToyState { resource: ResourceId::new(), value: 41, seq: 7 };
        let connected = DaemonStatus::connected("0.1.0", 1);
        assert_eq!(toy_label(&connected, Some(&toy)), "Toy resource: value 41, sequence 7");
        assert_eq!(toy_label(&connected, None), "Toy resource: none");
        assert_eq!(toy_label(&DaemonStatus::Offline, None), "Toy resource: none");
        // A value that is not live says so.
        let lost = DaemonStatus::reconnecting(1, "gone");
        assert_eq!(toy_label(&lost, Some(&toy)), "Toy resource: value 41, sequence 7 (last known)");
    }

    #[test]
    fn the_warning_is_one_plain_line() {
        assert!(!INSIDE_JOB_WARNING.contains('\n'));
        assert!(!INSIDE_JOB_WARNING.contains("  "), "the line continuation left no gap");
        assert!(INSIDE_JOB_WARNING.starts_with("Warning: "));
    }
}

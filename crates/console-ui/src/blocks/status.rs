//! Command status and timing as icon, text and colour role (spec §4.6, §7.5, §5.4 rule 6).
//!
//! A status is never shown by colour alone: [`status_presentation`] always gives an icon and a
//! text, and the colour is only a third signal. Nothing is claimed that was not received: an
//! exit code is shown only when the shell reported one.

use console_domain::{CommandStatus, ExitInfo};

/// The icon of a command status (spec §4.6). Each status has its own shape, so the icons
/// differ without colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StatusIcon {
    /// Still executing.
    Running,
    /// Ended with exit code 0.
    Succeeded,
    /// Ended with a non-zero exit code.
    Failed,
    /// Closed without its end marker.
    Interrupted,
    /// Ended; the exit code is not known.
    Unknown,
}

impl StatusIcon {
    /// Stable identifier of the icon, for themes and tests.
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Self::Running => "status.running",
            Self::Succeeded => "status.succeeded",
            Self::Failed => "status.failed",
            Self::Interrupted => "status.interrupted",
            Self::Unknown => "status.unknown",
        }
    }

    /// The glyph that is drawn for the icon when nothing moves. For a running command with
    /// motion allowed, see [`running_glyph`].
    #[must_use]
    pub fn glyph(self) -> &'static str {
        match self {
            Self::Running => "●",
            Self::Succeeded => "✓",
            Self::Failed => "✗",
            Self::Interrupted => "■",
            Self::Unknown => "?",
        }
    }
}

/// Which theme colour a status is drawn in. The colour repeats what icon and text already say
/// (spec §7.5: no colour-only status).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColorRole {
    /// Work in progress.
    Info,
    /// A good outcome.
    Success,
    /// A bad outcome.
    Failure,
    /// An outcome that needs attention but is not a reported failure.
    Warning,
    /// No judgement: the outcome is not known.
    Neutral,
}

/// How a command status is shown: icon, text and colour role (spec §4.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusPresentation {
    /// The icon.
    pub icon: StatusIcon,
    /// The text next to the icon, for example `failed · exit 101`.
    pub text: String,
    /// The same statement for assistive technology, for example `failed, exit code 101`.
    pub spoken: String,
    /// The colour role.
    pub role: ColorRole,
}

/// How to show `status` for a command whose reported exit is `exit` (spec §4.6, §5.4 rule 6).
///
/// `status` is what [`console_domain::CommandMeta::status`] returns. The two arguments
/// normally agree; when they do not, the function never claims more than was received:
///
/// | status        | exit                 | text                |
/// |---------------|----------------------|---------------------|
/// | `Running`     | anything             | `running` (a stale exit is never shown) |
/// | `Succeeded`   | `Code(0)`            | `succeeded`         |
/// | `Failed`      | `Code(n)`, `n != 0`  | `failed · exit n`   |
/// | `Interrupted` | anything             | `interrupted`       |
/// | `Unknown`     | anything             | `exit unknown`      |
/// | `Succeeded` or `Failed` | anything else | `exit unknown`: the exit does not support the claim |
#[must_use]
pub fn status_presentation(status: CommandStatus, exit: Option<ExitInfo>) -> StatusPresentation {
    let fixed = |icon, text: &str, role| StatusPresentation {
        icon,
        text: text.to_owned(),
        spoken: text.to_owned(),
        role,
    };
    match (status, exit) {
        (CommandStatus::Running, _) => fixed(StatusIcon::Running, "running", ColorRole::Info),
        (CommandStatus::Interrupted, _) => {
            fixed(StatusIcon::Interrupted, "interrupted", ColorRole::Warning)
        }
        (CommandStatus::Succeeded, Some(ExitInfo::Code(0))) => {
            fixed(StatusIcon::Succeeded, "succeeded", ColorRole::Success)
        }
        (CommandStatus::Failed, Some(ExitInfo::Code(code))) if code != 0 => StatusPresentation {
            icon: StatusIcon::Failed,
            text: format!("failed · exit {code}"),
            spoken: format!("failed, exit code {code}"),
            role: ColorRole::Failure,
        },
        (CommandStatus::Unknown | CommandStatus::Succeeded | CommandStatus::Failed, _) => {
            fixed(StatusIcon::Unknown, "exit unknown", ColorRole::Neutral)
        }
    }
}

/// The glyphs a running mark steps through, one step per second.
pub const RUNNING_STEPS: [&str; 4] = ["◐", "◓", "◑", "◒"];

/// The mark of a running command after `clock_ms` milliseconds (spec §4.2 "reduced motion").
///
/// With motion allowed the mark steps through [`RUNNING_STEPS`] once per second, in the same
/// frame in which the running time changes, so it costs no frame of its own. With
/// `reduce_motion` it is the static [`StatusIcon::Running`] glyph.
#[must_use]
pub fn running_glyph(clock_ms: u64, reduce_motion: bool) -> &'static str {
    if reduce_motion {
        return StatusIcon::Running.glyph();
    }
    // The remainder is below 4, so the cast is exact.
    RUNNING_STEPS[((clock_ms / 1000) % 4) as usize]
}

/// A duration as it is shown in a block header (spec §4.6): `0.8 s`, `12 s`, `3 m 05 s`,
/// `1 h 02 m`.
///
/// Below ten seconds the tenth of a second is shown; from one minute on the two largest units.
/// The value is cut, never rounded up: a command that took 59.99 s did not take a minute.
#[must_use]
pub fn format_duration(ms: u64) -> String {
    if ms < 10_000 {
        format!("{}.{} s", ms / 1000, ms % 1000 / 100)
    } else {
        format_running_time(ms)
    }
}

/// The time a command has been running, in whole seconds: `0 s`, `12 s`, `3 m 05 s`,
/// `1 h 02 m`. No fraction is shown, because the header updates once per second.
#[must_use]
pub fn format_running_time(ms: u64) -> String {
    let seconds = ms / 1000;
    if seconds < 60 {
        format!("{seconds} s")
    } else if seconds < 3600 {
        format!("{} m {:02} s", seconds / 60, seconds % 60)
    } else {
        format!("{} h {:02} m", seconds / 3600, seconds % 3600 / 60)
    }
}

/// A duration in words, for assistive technology: `0.8 seconds`, `12 seconds`,
/// `3 minutes 5 seconds`, `1 hour 2 minutes`. It states the same value as
/// [`format_duration`], or as [`format_running_time`] when `whole_seconds` is set.
#[must_use]
pub fn spoken_duration(ms: u64, whole_seconds: bool) -> String {
    fn unit(count: u64, name: &str) -> String {
        if count == 1 { format!("1 {name}") } else { format!("{count} {name}s") }
    }
    fn two(major: String, minor_count: u64, minor_name: &str) -> String {
        if minor_count == 0 { major } else { format!("{major} {}", unit(minor_count, minor_name)) }
    }

    let seconds = ms / 1000;
    let tenths = ms % 1000 / 100;
    if ms < 10_000 && !whole_seconds && tenths != 0 {
        format!("{seconds}.{tenths} seconds")
    } else if seconds < 60 {
        unit(seconds, "second")
    } else if seconds < 3600 {
        two(unit(seconds / 60, "minute"), seconds % 60, "second")
    } else {
        two(unit(seconds / 3600, "hour"), seconds % 3600 / 60, "minute")
    }
}

/// A row count with thousands separators: `1 row`, `5,000 rows`.
#[must_use]
pub fn format_rows(rows: u64) -> String {
    let digits = rows.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    if rows == 1 { format!("{grouped} row") } else { format!("{grouped} rows") }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXITS: [Option<ExitInfo>; 6] = [
        None,
        Some(ExitInfo::Unknown),
        Some(ExitInfo::Code(0)),
        Some(ExitInfo::Code(1)),
        Some(ExitInfo::Code(101)),
        Some(ExitInfo::Code(-1073741510)),
    ];

    const STATUSES: [CommandStatus; 5] = [
        CommandStatus::Running,
        CommandStatus::Succeeded,
        CommandStatus::Failed,
        CommandStatus::Interrupted,
        CommandStatus::Unknown,
    ];

    /// `(icon id, text, spoken, role)` of a presentation.
    fn shown(
        status: CommandStatus,
        exit: Option<ExitInfo>,
    ) -> (&'static str, String, String, ColorRole) {
        let presentation = status_presentation(status, exit);
        (presentation.icon.id(), presentation.text, presentation.spoken, presentation.role)
    }

    fn fixed(
        icon: &'static str,
        text: &str,
        role: ColorRole,
    ) -> (&'static str, String, String, ColorRole) {
        (icon, text.to_owned(), text.to_owned(), role)
    }

    /// Every status with every exit: the whole table, written out.
    #[test]
    fn every_status_and_exit_combination_has_icon_text_and_role() {
        use CommandStatus::{Failed, Interrupted, Running, Succeeded, Unknown};

        let running = fixed("status.running", "running", ColorRole::Info);
        let succeeded = fixed("status.succeeded", "succeeded", ColorRole::Success);
        let interrupted = fixed("status.interrupted", "interrupted", ColorRole::Warning);
        let unknown = fixed("status.unknown", "exit unknown", ColorRole::Neutral);
        let failed = |code: i32| {
            (
                "status.failed",
                format!("failed · exit {code}"),
                format!("failed, exit code {code}"),
                ColorRole::Failure,
            )
        };

        // A running command shows no exit, whatever stale value the metadata holds.
        for exit in EXITS {
            assert_eq!(shown(Running, exit), running, "{exit:?}");
        }
        // An interrupted command has no end marker: no exit is claimed.
        for exit in EXITS {
            assert_eq!(shown(Interrupted, exit), interrupted, "{exit:?}");
        }
        for exit in EXITS {
            assert_eq!(shown(Unknown, exit), unknown, "{exit:?}");
        }

        assert_eq!(shown(Succeeded, Some(ExitInfo::Code(0))), succeeded);
        assert_eq!(shown(Failed, Some(ExitInfo::Code(1))), failed(1));
        assert_eq!(shown(Failed, Some(ExitInfo::Code(101))), failed(101));
        assert_eq!(shown(Failed, Some(ExitInfo::Code(-1073741510))), failed(-1073741510));

        // A claim the exit does not support is not repeated (spec §5.4 rule 6).
        for exit in [None, Some(ExitInfo::Unknown), Some(ExitInfo::Code(1))] {
            assert_eq!(shown(Succeeded, exit), unknown, "succeeded with {exit:?}");
        }
        for exit in [None, Some(ExitInfo::Unknown), Some(ExitInfo::Code(0))] {
            assert_eq!(shown(Failed, exit), unknown, "failed with {exit:?}");
        }
    }

    /// The glyph of every status, pinned: a check mark must never come to stand for a failure
    /// (spec §4.6, §7.5: the icon is one of the signals that are not colour).
    #[test]
    fn every_status_has_its_pinned_glyph() {
        use CommandStatus::{Failed, Interrupted, Running, Succeeded, Unknown};

        assert_eq!(StatusIcon::Running.glyph(), "●");
        assert_eq!(StatusIcon::Succeeded.glyph(), "✓");
        assert_eq!(StatusIcon::Failed.glyph(), "✗");
        assert_eq!(StatusIcon::Interrupted.glyph(), "■");
        assert_eq!(StatusIcon::Unknown.glyph(), "?");
        assert_eq!(RUNNING_STEPS, ["◐", "◓", "◑", "◒"]);

        // From the status of a command to the glyph next to its text.
        let table = [
            (Running, None, "running", "●"),
            (Succeeded, Some(ExitInfo::Code(0)), "succeeded", "✓"),
            (Failed, Some(ExitInfo::Code(101)), "failed · exit 101", "✗"),
            (Interrupted, None, "interrupted", "■"),
            (Unknown, Some(ExitInfo::Unknown), "exit unknown", "?"),
            (Unknown, None, "exit unknown", "?"),
            // A claim the exit does not support gets the glyph of "exit unknown" too.
            (Succeeded, Some(ExitInfo::Code(1)), "exit unknown", "?"),
            (Failed, Some(ExitInfo::Code(0)), "exit unknown", "?"),
        ];
        for (status, exit, text, glyph) in table {
            let presentation = status_presentation(status, exit);
            assert_eq!(
                (presentation.text.as_str(), presentation.icon.glyph()),
                (text, glyph),
                "{status:?} with {exit:?}"
            );
        }
    }

    #[test]
    fn no_status_is_shown_by_colour_alone() {
        for status in STATUSES {
            for exit in EXITS {
                let presentation = status_presentation(status, exit);
                assert!(!presentation.text.is_empty(), "{status:?} {exit:?}");
                assert!(!presentation.spoken.is_empty(), "{status:?} {exit:?}");
                assert!(!presentation.icon.glyph().is_empty(), "{status:?} {exit:?}");
            }
        }

        // Icons, ids and texts differ between the five states: none needs its colour.
        let icons = [
            StatusIcon::Running,
            StatusIcon::Succeeded,
            StatusIcon::Failed,
            StatusIcon::Interrupted,
            StatusIcon::Unknown,
        ];
        let glyphs: std::collections::BTreeSet<_> = icons.iter().map(|icon| icon.glyph()).collect();
        let ids: std::collections::BTreeSet<_> = icons.iter().map(|icon| icon.id()).collect();
        assert_eq!(glyphs.len(), icons.len());
        assert_eq!(ids.len(), icons.len());
        for step in RUNNING_STEPS {
            assert!(!glyphs.contains(step) || step == StatusIcon::Running.glyph());
        }
    }

    #[test]
    fn an_exit_code_is_shown_only_when_it_was_reported() {
        for status in STATUSES {
            for exit in EXITS {
                let presentation = status_presentation(status, exit);
                let shows_a_code =
                    presentation.text.contains("exit ") && presentation.text != "exit unknown";
                let claims_a_code = shows_a_code || presentation.spoken.contains("exit code");
                if claims_a_code {
                    let Some(ExitInfo::Code(code)) = exit else {
                        panic!("{status:?} with {exit:?} shows {:?}", presentation.text);
                    };
                    assert!(presentation.text.ends_with(&format!("exit {code}")));
                    assert!(presentation.spoken.ends_with(&format!("exit code {code}")));
                }
            }
        }
    }

    #[test]
    fn durations_are_cut_to_the_two_largest_units() {
        let table = [
            (0, "0.0 s"),
            (1, "0.0 s"),
            (99, "0.0 s"),
            (100, "0.1 s"),
            (800, "0.8 s"),
            (999, "0.9 s"),
            (1_000, "1.0 s"),
            (1_549, "1.5 s"),
            (9_999, "9.9 s"),
            (10_000, "10 s"),
            (12_000, "12 s"),
            (12_999, "12 s"),
            (59_999, "59 s"),
            (60_000, "1 m 00 s"),
            (185_000, "3 m 05 s"),
            (3_599_999, "59 m 59 s"),
            (3_600_000, "1 h 00 m"),
            (3_720_000, "1 h 02 m"),
            (3_779_999, "1 h 02 m"),
            (86_400_000, "24 h 00 m"),
            (360_000_000, "100 h 00 m"),
            (u64::MAX, "5124095576030 h 25 m"),
        ];
        for (ms, expected) in table {
            assert_eq!(format_duration(ms), expected, "{ms} ms");
        }
    }

    #[test]
    fn running_time_is_whole_seconds() {
        let table = [
            (0, "0 s"),
            (999, "0 s"),
            (1_000, "1 s"),
            (9_999, "9 s"),
            (59_999, "59 s"),
            (185_000, "3 m 05 s"),
            (3_720_000, "1 h 02 m"),
            (u64::MAX, "5124095576030 h 25 m"),
        ];
        for (ms, expected) in table {
            assert_eq!(format_running_time(ms), expected, "{ms} ms");
        }
    }

    #[test]
    fn spoken_durations_say_what_is_shown() {
        let table = [
            (0, "0 seconds", "0 seconds"),
            (800, "0.8 seconds", "0 seconds"),
            (1_000, "1 second", "1 second"),
            (1_500, "1.5 seconds", "1 second"),
            (2_000, "2 seconds", "2 seconds"),
            (12_000, "12 seconds", "12 seconds"),
            (60_000, "1 minute", "1 minute"),
            (61_000, "1 minute 1 second", "1 minute 1 second"),
            (185_000, "3 minutes 5 seconds", "3 minutes 5 seconds"),
            (3_600_000, "1 hour", "1 hour"),
            (3_720_000, "1 hour 2 minutes", "1 hour 2 minutes"),
            (7_260_000, "2 hours 1 minute", "2 hours 1 minute"),
        ];
        for (ms, finished, running) in table {
            assert_eq!(spoken_duration(ms, false), finished, "{ms} ms");
            assert_eq!(spoken_duration(ms, true), running, "{ms} ms, whole seconds");
        }
    }

    #[test]
    fn the_running_mark_steps_once_per_second_unless_motion_is_reduced() {
        assert_eq!(running_glyph(0, false), "◐");
        assert_eq!(running_glyph(999, false), "◐");
        assert_eq!(running_glyph(1_000, false), "◓");
        assert_eq!(running_glyph(2_500, false), "◑");
        assert_eq!(running_glyph(3_000, false), "◒");
        assert_eq!(running_glyph(4_000, false), "◐");
        assert_eq!(running_glyph(u64::MAX, false), RUNNING_STEPS[3]);

        for clock_ms in [0, 999, 1_000, 2_500, 3_000, 4_000, u64::MAX] {
            assert_eq!(running_glyph(clock_ms, true), "●", "{clock_ms} ms");
        }
    }

    #[test]
    fn row_counts_are_grouped_in_thousands() {
        let table = [
            (0, "0 rows"),
            (1, "1 row"),
            (2, "2 rows"),
            (999, "999 rows"),
            (1_000, "1,000 rows"),
            (5_000, "5,000 rows"),
            (1_234_567, "1,234,567 rows"),
            (u64::MAX, "18,446,744,073,709,551,615 rows"),
        ];
        for (rows, expected) in table {
            assert_eq!(format_rows(rows), expected);
        }
    }
}

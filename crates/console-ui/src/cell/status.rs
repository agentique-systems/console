//! Run status and timing as icon, text and colour role (spec §3.4, §8.5).
//!
//! A status is never shown by colour alone: [`status_presentation`] always gives an icon and a
//! text, and the colour is only a third signal. Nothing is claimed that was not received: an
//! exit code is shown only when the run's status carries one.

use console_domain::run::RunStatus;

/// The icon of a run status (spec §3.4). Each status has its own shape, so the icons differ
/// without colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StatusIcon {
    /// Waiting for the kernel.
    Queued,
    /// Started; live.
    Running,
    /// Exit status 0.
    Succeeded,
    /// A non-zero exit status.
    Failed,
    /// Ended by the user's interrupt, or by kernel loss.
    Interrupted,
    /// Ended; the kernel cannot report the exit status.
    Unknown,
}

impl StatusIcon {
    /// Stable identifier of the icon, for themes and tests.
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Self::Queued => "status.queued",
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
            Self::Queued => "◌",
            Self::Running => "●",
            Self::Succeeded => "✓",
            Self::Failed => "✗",
            Self::Interrupted => "■",
            Self::Unknown => "?",
        }
    }
}

/// Which theme colour a status is drawn in. The colour repeats what icon and text already say
/// (spec §3.4, §8.5: no colour-only status).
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
    /// No judgement: waiting, or the outcome is not known.
    Neutral,
}

/// How a run status is shown: icon, text and colour role (spec §3.4).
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

/// How to show `status` (spec §3.4 table "Status"):
///
/// | status            | text               | spoken                 |
/// |-------------------|--------------------|------------------------|
/// | `Queued`          | `queued`           | `queued`               |
/// | `Running`         | `running`          | `running`              |
/// | `Succeeded`       | `succeeded`        | `succeeded`            |
/// | `Failed(n)`       | `failed · exit n`  | `failed, exit code n`  |
/// | `Interrupted`     | `interrupted`      | `interrupted`          |
/// | `Unknown`         | `exit unknown`     | `exit unknown`         |
///
/// `Failed(0)` cannot occur (a run with exit status 0 succeeded, `console_domain::run`); it is
/// shown as `exit unknown` rather than as a failure with exit 0.
#[must_use]
pub fn status_presentation(status: RunStatus) -> StatusPresentation {
    let fixed = |icon, text: &str, role| StatusPresentation {
        icon,
        text: text.to_owned(),
        spoken: text.to_owned(),
        role,
    };
    match status {
        RunStatus::Queued => fixed(StatusIcon::Queued, "queued", ColorRole::Neutral),
        RunStatus::Running => fixed(StatusIcon::Running, "running", ColorRole::Info),
        RunStatus::Succeeded => fixed(StatusIcon::Succeeded, "succeeded", ColorRole::Success),
        RunStatus::Failed(code) if code != 0 => StatusPresentation {
            icon: StatusIcon::Failed,
            text: format!("failed · exit {code}"),
            spoken: format!("failed, exit code {code}"),
            role: ColorRole::Failure,
        },
        RunStatus::Interrupted => fixed(StatusIcon::Interrupted, "interrupted", ColorRole::Warning),
        RunStatus::Unknown | RunStatus::Failed(_) => {
            fixed(StatusIcon::Unknown, "exit unknown", ColorRole::Neutral)
        }
    }
}

/// The glyphs a running mark steps through, one step per second.
pub const RUNNING_STEPS: [&str; 4] = ["◐", "◓", "◑", "◒"];

/// The mark of a running command after `clock_ms` milliseconds (spec §3.1 "reduced motion").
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

/// A duration as it is shown in a cell header (spec §3.4): `0.8 s`, `12 s`, `3 m 05 s`,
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

/// A number with thousands separators: `5,000`.
#[must_use]
pub fn format_number(number: u64) -> String {
    let digits = number.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// A count with thousands separators and its noun: `1 line`, `5,000 lines`.
#[must_use]
pub fn format_count(count: u64, singular: &str, plural: &str) -> String {
    let noun = if count == 1 { singular } else { plural };
    format!("{} {noun}", format_number(count))
}

/// A line count with thousands separators: `1 line`, `5,000 lines`.
#[must_use]
pub fn format_lines(lines: u64) -> String {
    format_count(lines, "line", "lines")
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATUSES: [RunStatus; 8] = [
        RunStatus::Queued,
        RunStatus::Running,
        RunStatus::Succeeded,
        RunStatus::Failed(1),
        RunStatus::Failed(101),
        RunStatus::Failed(-1_073_741_510),
        RunStatus::Interrupted,
        RunStatus::Unknown,
    ];

    /// `(icon id, text, spoken, role)` of a presentation.
    fn shown(status: RunStatus) -> (&'static str, String, String, ColorRole) {
        let presentation = status_presentation(status);
        (presentation.icon.id(), presentation.text, presentation.spoken, presentation.role)
    }

    fn fixed(
        icon: &'static str,
        text: &str,
        role: ColorRole,
    ) -> (&'static str, String, String, ColorRole) {
        (icon, text.to_owned(), text.to_owned(), role)
    }

    /// Every status: the whole table of spec §3.4, written out.
    #[test]
    fn every_status_has_icon_text_and_role() {
        let failed = |code: i32| {
            (
                "status.failed",
                format!("failed · exit {code}"),
                format!("failed, exit code {code}"),
                ColorRole::Failure,
            )
        };
        assert_eq!(shown(RunStatus::Queued), fixed("status.queued", "queued", ColorRole::Neutral));
        assert_eq!(shown(RunStatus::Running), fixed("status.running", "running", ColorRole::Info));
        assert_eq!(
            shown(RunStatus::Succeeded),
            fixed("status.succeeded", "succeeded", ColorRole::Success)
        );
        assert_eq!(shown(RunStatus::Failed(1)), failed(1));
        assert_eq!(shown(RunStatus::Failed(101)), failed(101));
        assert_eq!(shown(RunStatus::Failed(-1_073_741_510)), failed(-1_073_741_510));
        assert_eq!(
            shown(RunStatus::Interrupted),
            fixed("status.interrupted", "interrupted", ColorRole::Warning)
        );
        assert_eq!(
            shown(RunStatus::Unknown),
            fixed("status.unknown", "exit unknown", ColorRole::Neutral)
        );
        // A failure with exit 0 does not exist; it is not shown as one.
        assert_eq!(
            shown(RunStatus::Failed(0)),
            fixed("status.unknown", "exit unknown", ColorRole::Neutral)
        );
    }

    /// The glyph of every status, pinned: a check mark must never come to stand for a failure
    /// (spec §3.4, §8.5: the icon is one of the signals that are not colour).
    #[test]
    fn every_status_has_its_pinned_glyph() {
        let table = [
            (RunStatus::Queued, "◌"),
            (RunStatus::Running, "●"),
            (RunStatus::Succeeded, "✓"),
            (RunStatus::Failed(101), "✗"),
            (RunStatus::Interrupted, "■"),
            (RunStatus::Unknown, "?"),
        ];
        for (status, glyph) in table {
            assert_eq!(status_presentation(status).icon.glyph(), glyph, "{status:?}");
        }
        assert_eq!(RUNNING_STEPS, ["◐", "◓", "◑", "◒"]);
    }

    #[test]
    fn no_status_is_shown_by_colour_alone() {
        for status in STATUSES {
            let presentation = status_presentation(status);
            assert!(!presentation.text.is_empty(), "{status:?}");
            assert!(!presentation.spoken.is_empty(), "{status:?}");
            assert!(!presentation.icon.glyph().is_empty(), "{status:?}");
        }

        // Icons, ids and texts differ between the six states: none needs its colour.
        let icons = [
            StatusIcon::Queued,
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
            assert!(!glyphs.contains(step));
        }
    }

    #[test]
    fn an_exit_code_is_shown_only_when_the_status_carries_one() {
        for status in STATUSES {
            let presentation = status_presentation(status);
            let claims_a_code = presentation.spoken.contains("exit code");
            match status {
                RunStatus::Failed(code) if code != 0 => {
                    assert!(presentation.text.ends_with(&format!("exit {code}")));
                    assert!(presentation.spoken.ends_with(&format!("exit code {code}")));
                }
                _ => assert!(!claims_a_code, "{status:?} claims {:?}", presentation.spoken),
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
    fn line_counts_are_grouped_in_thousands() {
        let table = [
            (0, "0 lines"),
            (1, "1 line"),
            (2, "2 lines"),
            (999, "999 lines"),
            (1_000, "1,000 lines"),
            (5_000, "5,000 lines"),
            (1_234_567, "1,234,567 lines"),
            (u64::MAX, "18,446,744,073,709,551,615 lines"),
        ];
        for (lines, expected) in table {
            assert_eq!(format_lines(lines), expected);
        }
        assert_eq!(format_count(1, "earlier run", "earlier runs"), "1 earlier run");
        assert_eq!(format_count(2, "earlier run", "earlier runs"), "2 earlier runs");
    }
}

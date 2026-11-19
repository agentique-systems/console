//! UTC timestamps for tags, run IDs, ages, and the timestamps the AWS CLI prints, without a
//! date-time dependency. All values are seconds since the Unix epoch.

use std::time::{SystemTime, UNIX_EPOCH};

/// The current time.
pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// `2026-11-15T19:04:05Z`.
pub fn format_utc(secs: u64) -> String {
    let (y, m, d, hh, mm, ss) = split(secs);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

/// `20261115-190405`, for run IDs and image names.
pub fn compact(secs: u64) -> String {
    let (y, m, d, hh, mm, ss) = split(secs);
    format!("{y:04}{m:02}{d:02}-{hh:02}{mm:02}{ss:02}")
}

/// A new ID for a run, a bake, or a trial build: UTC time plus 16 random bits, for example
/// `20261115-190405-a1b2`. The random part keeps two IDs made in the same second apart (they
/// name bundles, results, and images, which must not collide).
pub fn new_id() -> String {
    use std::hash::{BuildHasher as _, Hasher as _};
    let random = std::collections::hash_map::RandomState::new().build_hasher().finish() & 0xffff;
    format!("{}-{random:04x}", compact(now()))
}

/// A short duration: `45s`, `12m`, `1h05m`, `2d03h`.
pub fn age(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        3600..86_400 => format!("{}h{:02}m", secs / 3600, secs % 3600 / 60),
        _ => format!("{}d{:02}h", secs / 86_400, secs % 86_400 / 3600),
    }
}

/// Parses `YYYY-MM-DDTHH:MM:SS`, optionally with a fraction, followed by `Z`, `+HH:MM`,
/// `-HH:MM`, or nothing (UTC). This covers every timestamp the AWS CLI prints.
pub fn parse_utc(text: &str) -> Option<u64> {
    let bytes = text.as_bytes();
    if bytes.len() < 19
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let field = |from: usize, to: usize| -> Option<i64> {
        let digits = text.get(from..to)?;
        if !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        digits.parse().ok()
    };
    let (year, month, day) = (field(0, 4)?, field(5, 7)?, field(8, 10)?);
    let (hour, minute, second) = (field(11, 13)?, field(14, 16)?, field(17, 19)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 {
        return None;
    }
    if second > 60 {
        return None;
    }
    let mut rest = &text[19..];
    if let Some(fraction) = rest.strip_prefix('.') {
        rest = fraction.trim_start_matches(|c: char| c.is_ascii_digit());
    }
    let offset = match rest {
        "" | "Z" | "z" => 0,
        _ => {
            let sign = match rest.as_bytes()[0] {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let hhmm = &rest[1..];
            if hhmm.len() != 5 || hhmm.as_bytes()[2] != b':' {
                return None;
            }
            let hours: i64 = hhmm[..2].parse().ok()?;
            let minutes: i64 = hhmm[3..].parse().ok()?;
            sign * (hours * 3600 + minutes * 60)
        }
    };
    let days = days_from_civil(year, month, day);
    let secs = days * 86_400 + hour * 3600 + minute * 60 + second - offset;
    u64::try_from(secs).ok()
}

fn split(secs: u64) -> (i64, i64, i64, u64, u64, u64) {
    let days = i64::try_from(secs / 86_400).unwrap_or(i64::MAX / 2);
    let (y, m, d) = civil_from_days(days);
    let rem = secs % 86_400;
    (y, m, d, rem / 3600, rem % 3600 / 60, rem % 60)
}

/// Days since 1970-01-01 of a proleptic Gregorian date (H. Hinnant, "chrono-compatible
/// low-level date algorithms").
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The inverse of [`days_from_civil`].
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_instants_format_and_parse() {
        assert_eq!(format_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(format_utc(1_794_769_445), "2026-11-15T19:04:05Z");
        assert_eq!(compact(1_794_769_445), "20261115-190405");
        assert_eq!(parse_utc("2026-11-15T19:04:05Z"), Some(1_794_769_445));
        assert_eq!(parse_utc("2026-11-15T19:04:05.000Z"), Some(1_794_769_445));
        assert_eq!(parse_utc("2026-11-15T19:04:05+00:00"), Some(1_794_769_445));
        assert_eq!(parse_utc("2026-11-15T20:04:05+01:00"), Some(1_794_769_445));
        assert_eq!(parse_utc("2026-11-15T18:34:05-00:30"), Some(1_794_769_445));
        assert_eq!(parse_utc("2026-11-15T19:04:05.123456+00:00"), Some(1_794_769_445));
    }

    #[test]
    fn ids_are_utc_time_then_four_hex_digits_and_differ_within_a_second() {
        let id = new_id();
        let bytes = id.as_bytes();
        assert_eq!(id.len(), "20261115-190405-a1b2".len(), "{id}");
        assert_eq!((bytes[8], bytes[15]), (b'-', b'-'), "{id}");
        assert!(id[..8].bytes().chain(id[9..15].bytes()).all(|b| b.is_ascii_digit()), "{id}");
        assert!(id[16..].bytes().all(|b| b.is_ascii_hexdigit()), "{id}");
        // Ten IDs made at once: the random part keeps them apart (a collision of all ten in
        // 16 bits would be a broken generator, not chance).
        let ids: std::collections::HashSet<String> = (0..10).map(|_| new_id()).collect();
        assert!(ids.len() > 1, "{ids:?}");
    }

    #[test]
    fn formatting_round_trips_over_many_days() {
        let mut secs = 0;
        while secs < 4_102_444_800 {
            assert_eq!(parse_utc(&format_utc(secs)), Some(secs), "{secs}");
            secs += 86_400 * 7 + 3_661;
        }
    }

    #[test]
    fn malformed_timestamps_are_rejected() {
        for text in [
            "",
            "2026-11-15",
            "2026-13-15T19:04:05Z",
            "2026-11-15T24:04:05Z",
            "2026-11-15X19:04:05Z",
            "2026-11-15T19:04:05+0100",
            "2026-11-15T19:04:05 UTC",
            "20x6-11-15T19:04:05Z",
        ] {
            assert_eq!(parse_utc(text), None, "{text}");
        }
    }

    #[test]
    fn ages_are_short() {
        assert_eq!(age(45), "45s");
        assert_eq!(age(12 * 60 + 5), "12m");
        assert_eq!(age(3600 + 5 * 60), "1h05m");
        assert_eq!(age(2 * 86_400 + 3 * 3600), "2d03h");
    }
}

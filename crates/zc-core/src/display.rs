//! Text for people: relative times, short dates, file-stamp titles and byte sizes. Pure, so the
//! UI and the tests share one answer.

const MONTHS: [&str; 12] =
    ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
const DAY: i64 = 86_400;

/// Converts days since `1970-01-01` to `(year, month, day)` in the proleptic Gregorian calendar
/// (Howard Hinnant's `civil_from_days`).
#[must_use]
pub fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

/// The three-letter English month name for `month` in `1..=12`.
#[must_use]
pub fn month_abbr(month: u32) -> &'static str {
    MONTHS[(month.clamp(1, 12) - 1) as usize]
}

/// How long ago `then_secs` was at `now_secs` (both Unix seconds): "just now", "5 min ago",
/// "18 h ago", "yesterday", "3 days ago", then a UTC date like "Nov 12".
#[must_use]
pub fn relative_time(now_secs: i64, then_secs: i64) -> String {
    let secs = now_secs.saturating_sub(then_secs).max(0);
    match secs {
        0..60 => "just now".to_owned(),
        60..3_600 => format!("{} min ago", secs / 60),
        3_600..DAY => format!("{} h ago", secs / 3_600),
        DAY..172_800 => "yesterday".to_owned(),
        172_800..604_800 => format!("{} days ago", secs / DAY),
        _ => {
            let (_, month, day) = civil_from_days(then_secs.div_euclid(DAY));
            format!("{} {day}", month_abbr(month))
        }
    }
}

/// Rewrites a file stamp inside a clip title (`2026-11-30 02-37-48`) as `Nov 30, 02:37`. Text
/// around the stamp ("recovered ", " (edited)") stays; a title without a stamp is returned as
/// is. Display only: the file name never changes.
#[must_use]
pub fn friendly_stamp(title: &str) -> String {
    const LEN: usize = 19;
    let b = title.as_bytes();
    let at = (0..b.len().saturating_sub(LEN - 1)).find(|&i| {
        b[i..i + LEN].iter().enumerate().all(|(k, c)| match k {
            4 | 7 | 13 | 16 => *c == b'-',
            10 => *c == b' ',
            _ => c.is_ascii_digit(),
        }) && (i == 0 || !b[i - 1].is_ascii_digit())
            && b.get(i + LEN).is_none_or(|c| !c.is_ascii_digit())
    });
    let Some(i) = at else { return title.to_owned() };
    let num = |from: usize| title[i + from..i + from + 2].parse::<u32>().unwrap_or(0);
    let month = num(5);
    if !(1..=12).contains(&month) {
        return title.to_owned();
    }
    format!(
        "{}{} {}, {:02}:{:02}{}",
        &title[..i],
        month_abbr(month),
        num(8),
        num(11),
        num(14),
        &title[i + LEN..]
    )
}

/// A file size: KB under 1 MB, MB under 1 GB, then GB.
#[must_use]
pub fn format_size(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        format!("{:.1} GB", bytes as f64 / 1_000_000_000.0)
    } else if bytes >= 1_000_000 {
        format!("{:.1} MB", bytes as f64 / 1_000_000.0)
    } else if bytes >= 1_000 {
        format!("{} KB", bytes / 1_000)
    } else {
        "< 1 KB".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_time_steps() {
        let now = 20_782 * DAY + 3_600; // 2026-11-25 01:00 UTC
        assert_eq!(relative_time(now, now), "just now");
        assert_eq!(relative_time(now, now + 500), "just now");
        assert_eq!(relative_time(now, now - 300), "5 min ago");
        assert_eq!(relative_time(now, now - 18 * 3_600), "18 h ago");
        assert_eq!(relative_time(now, now - DAY), "yesterday");
        assert_eq!(relative_time(now, now - 2 * DAY), "2 days ago");
        assert_eq!(relative_time(now, now - 6 * DAY), "6 days ago");
        assert_eq!(relative_time(now, now - 13 * DAY), "Nov 12");
    }

    #[test]
    fn stamps_become_short_dates() {
        assert_eq!(friendly_stamp("2026-11-30 02-37-48"), "Nov 30, 02:37");
        assert_eq!(friendly_stamp("2026-11-30 02-37-48 (edited)"), "Nov 30, 02:37 (edited)");
        assert_eq!(friendly_stamp("recovered 2026-11-30 02-37-48"), "recovered Nov 30, 02:37");
        assert_eq!(friendly_stamp("Ace round (clip A)"), "Ace round (clip A)");
        assert_eq!(friendly_stamp("2026-13-30 02-37-48"), "2026-13-30 02-37-48");
    }

    #[test]
    fn sizes_pick_a_unit() {
        assert_eq!(format_size(999), "< 1 KB");
        assert_eq!(format_size(420_500), "420 KB");
        assert_eq!(format_size(787_600_000), "787.6 MB");
        assert_eq!(format_size(1_380_000_000), "1.4 GB");
    }
}

//! Short relative times for `[data-ts]` cells, rendered on the server so
//! the first paint already holds the final text (with
//! `data-ts-rendered="1"`): no hidden cell, and no column-width snap when
//! JS swaps a raw timestamp for "5h ago".
//!
//! The output must match `humanize` in `static/js/base.js` exactly, which
//! re-renders the cells on a timer: `"just now"`, `"42s ago"`, `"in 5m"`,
//! and a `YYYY-MM-DD` slice past 30 days.
//!
//! The long form for settings panels ("4 minutes ago", "Never") is
//! `handlers::settings::humanize_relative_time`.

/// Parse a SQLite `CURRENT_TIMESTAMP` string ("YYYY-MM-DD HH:MM:SS", UTC;
/// a `T` separator is accepted too) into Unix seconds.
pub fn parse_sqlite_utc(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.len() < 19 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' || (bytes[10] != b' ' && bytes[10] != b'T') {
        return None;
    }
    let year: i64 = std::str::from_utf8(&bytes[0..4]).ok()?.parse().ok()?;
    let month: i64 = std::str::from_utf8(&bytes[5..7]).ok()?.parse().ok()?;
    let day: i64 = std::str::from_utf8(&bytes[8..10]).ok()?.parse().ok()?;
    let hour: i64 = std::str::from_utf8(&bytes[11..13]).ok()?.parse().ok()?;
    let minute: i64 = std::str::from_utf8(&bytes[14..16]).ok()?.parse().ok()?;
    let second: i64 = std::str::from_utf8(&bytes[17..19]).ok()?.parse().ok()?;

    // Days from civil date: Howard Hinnant's date.h algorithm (public
    // domain), proleptic Gregorian.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days_since_epoch = era * 146097 + doe - 719468;

    Some(days_since_epoch * 86400 + hour * 3600 + minute * 60 + second)
}

/// Short relative time of `unix_ts` as seen at `now_ts`. `None` past 30
/// days, where the caller shows the date instead.
pub fn humanize_short(unix_ts: i64, now_ts: i64) -> Option<String> {
    let delta = now_ts - unix_ts;
    let abs = delta.unsigned_abs() as i64;
    let future = delta < 0;
    if abs < 5 {
        return Some("just now".to_string());
    }
    let (value, unit) = if abs < 60 {
        (abs, "s")
    } else if abs < 3600 {
        ((abs + 30) / 60, "m") // round-half-up
    } else if abs < 86400 {
        ((abs + 1800) / 3600, "h")
    } else if abs < 30 * 86400 {
        ((abs + 43200) / 86400, "d")
    } else {
        return None;
    };
    Some(if future {
        format!("in {}{}", value, unit)
    } else {
        format!("{}{} ago", value, unit)
    })
}

/// The short form of a SQLite timestamp, or its first 10 chars (the date)
/// when it is stale or doesn't parse. Never empty for a non-empty input.
pub fn humanize_sqlite_short(raw: &str, now_ts: i64) -> String {
    if raw.is_empty() {
        return String::new();
    }
    if let Some(unix_ts) = parse_sqlite_utc(raw)
        && let Some(rel) = humanize_short(unix_ts, now_ts)
    {
        return rel;
    }
    if raw.len() >= 10 && raw.is_char_boundary(10) {
        raw[..10].to_string()
    } else {
        raw.to_string()
    }
}

/// [`humanize_sqlite_short`] at the current time, for templates.
pub fn humanize_sqlite_short_now(raw: &str) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    humanize_sqlite_short(raw, now)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_sqlite_utc_handles_canonical_shape() {
        let ts = parse_sqlite_utc("2026-05-04 14:35:22").unwrap();
        assert!(ts > 1_700_000_000 && ts < 2_000_000_000);
    }

    #[test]
    fn parse_sqlite_utc_handles_iso_t_separator() {
        let ts1 = parse_sqlite_utc("2026-05-04 14:35:22").unwrap();
        let ts2 = parse_sqlite_utc("2026-05-04T14:35:22").unwrap();
        assert_eq!(ts1, ts2);
    }

    #[test]
    fn parse_sqlite_utc_rejects_short_or_malformed() {
        assert_eq!(parse_sqlite_utc(""), None);
        assert_eq!(parse_sqlite_utc("not a date"), None);
        assert_eq!(parse_sqlite_utc("2026-05-04"), None); // no time
        assert_eq!(parse_sqlite_utc("2026/05/04 14:35:22"), None); // wrong sep
    }

    #[test]
    fn humanize_short_under_5s_says_just_now() {
        let now: i64 = 1_700_000_000;
        assert_eq!(humanize_short(now, now).as_deref(), Some("just now"));
        assert_eq!(humanize_short(now - 4, now).as_deref(), Some("just now"));
    }

    #[test]
    fn humanize_short_seconds_to_minutes_to_hours_to_days() {
        let now: i64 = 1_700_000_000;
        assert_eq!(humanize_short(now - 30, now).as_deref(), Some("30s ago"));
        assert_eq!(humanize_short(now - 60, now).as_deref(), Some("1m ago"));
        assert_eq!(humanize_short(now - 3600, now).as_deref(), Some("1h ago"));
        assert_eq!(humanize_short(now - 86400, now).as_deref(), Some("1d ago"));
        assert_eq!(
            humanize_short(now - 5 * 86400, now).as_deref(),
            Some("5d ago")
        );
    }

    #[test]
    fn humanize_short_over_30d_returns_none() {
        let now: i64 = 1_700_000_000;
        assert!(humanize_short(now - 31 * 86400, now).is_none());
        assert!(humanize_short(now - 365 * 86400, now).is_none());
    }

    #[test]
    fn humanize_short_future_timestamps_use_in_prefix() {
        let now: i64 = 1_700_000_000;
        assert_eq!(humanize_short(now + 30, now).as_deref(), Some("in 30s"));
        assert_eq!(humanize_short(now + 60, now).as_deref(), Some("in 1m"));
    }

    #[test]
    fn humanize_sqlite_short_falls_back_to_date_for_stale_entries() {
        let now: i64 = 2_000_000_000; // 2033-ish
        assert_eq!(
            humanize_sqlite_short("2026-05-04 14:35:22", now),
            "2026-05-04"
        );
    }

    #[test]
    fn humanize_sqlite_short_falls_back_to_raw_for_unparseable_input() {
        let now: i64 = 1_700_000_000;
        assert_eq!(humanize_sqlite_short("garbage", now), "garbage");
        assert_eq!(humanize_sqlite_short("", now), "");
    }
}

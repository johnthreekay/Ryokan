//! Dates and times over the `time` crate. Everything is UTC.
//!
//! Ryokan stores Unix seconds or SQLite `CURRENT_TIMESTAMP` text and
//! never reads a local zone. The text shapes live in this one file
//! because other code reads several of them back: the recycle bin's
//! date folders, SQLite timestamps, the iCal stamp. Each shape has a
//! test below pinning the exact string.
//!
//! Functions that format a clock value return a `String`. Those that take
//! stored seconds return an `Option`, since a stored number can be out of
//! range (a restored database, an uploaded backup manifest).

use time::format_description::StaticFormatDescription;
use time::format_description::well_known::{Rfc2822, Rfc3339};
use time::macros::format_description;
use time::{Date, UtcDateTime};

/// `2026-08-05`. Recycle bin date folders, provider air dates, the
/// logs export file name.
const DATE: StaticFormatDescription = format_description!("[year]-[month]-[day]");

/// Reading side of [`DATE`]. A one-digit month or day is accepted
/// (`2026-8-5`). The year is four digits (a sign may come first) and the
/// text ends where the date does.
const DATE_LENIENT: StaticFormatDescription =
    format_description!("[year]-[month padding:none]-[day padding:none]");

/// `2026-08-05 09:03:07`, SQLite's `CURRENT_TIMESTAMP` form. Read
/// exactly: every field padded, one space in the middle.
const SQLITE: StaticFormatDescription =
    format_description!("[year]-[month]-[day] [hour]:[minute]:[second]");

/// `2026-08-05 09:03`, UTC. The upload time a Nyaa results row shows.
const MINUTE: StaticFormatDescription = format_description!("[year]-[month]-[day] [hour]:[minute]");

/// `2026-08-05 09:03 UTC`. Backup labels.
const MINUTE_UTC: StaticFormatDescription =
    format_description!("[year]-[month]-[day] [hour]:[minute] UTC");

/// `Aug 05, 2026 09:03`. An API key's created and last-used stamps.
const SHORT_STAMP: StaticFormatDescription =
    format_description!("[month repr:short] [day], [year] [hour]:[minute]");

/// `August 2026`. The calendar's month heading.
const MONTH_LABEL: StaticFormatDescription = format_description!("[month repr:long] [year]");

/// `Wednesday, Aug 5`. A day's name where the calendar is a list.
const DAY_LABEL: StaticFormatDescription =
    format_description!("[weekday], [month repr:short] [day padding:none]");

/// `Aug`. The calendar's mark on the first day of a month.
const MONTH_SHORT: StaticFormatDescription = format_description!("[month repr:short]");

/// `Aug 5`. One end of the calendar's week heading.
const MONTH_DAY: StaticFormatDescription =
    format_description!("[month repr:short] [day padding:none]");

/// `20260805T090307Z`, RFC 5545's UTC date-time.
const ICAL_UTC: StaticFormatDescription =
    format_description!("[year][month][day]T[hour][minute][second]Z");

/// `20260805`, RFC 5545's date: an all-day event's start and end.
const ICAL_DATE: StaticFormatDescription = format_description!("[year][month][day]");

const FORMATS: &str = "the value has every part its format description names";

/// The current instant.
pub fn now() -> UtcDateTime {
    UtcDateTime::now()
}

/// The current instant as Unix seconds.
pub fn now_unix() -> i64 {
    UtcDateTime::now().unix_timestamp()
}

/// The current UTC calendar date.
pub fn today() -> Date {
    UtcDateTime::now().date()
}

/// Unix seconds as an instant. `None` outside the years `time`
/// represents (-9999 to 9999).
pub fn from_unix(secs: i64) -> Option<UtcDateTime> {
    UtcDateTime::from_unix_timestamp(secs).ok()
}

/// `YYYY-MM-DD` as a date. The whole text has to be the date.
pub fn parse_date(text: &str) -> Option<Date> {
    Date::parse(text, DATE_LENIENT).ok()
}

/// A date as `YYYY-MM-DD`.
pub fn format_date(date: Date) -> String {
    date.format(DATE).expect(FORMATS)
}

/// The first second of a UTC day, as Unix seconds.
pub fn day_start(day: Date) -> i64 {
    day.midnight().as_utc().unix_timestamp()
}

/// A SQLite `CURRENT_TIMESTAMP` value (`YYYY-MM-DD HH:MM:SS`, UTC) as
/// an instant.
pub fn parse_sqlite(text: &str) -> Option<UtcDateTime> {
    UtcDateTime::parse(text, SQLITE).ok()
}

/// An instant in SQLite's `CURRENT_TIMESTAMP` form.
pub fn format_sqlite(at: UtcDateTime) -> String {
    at.format(SQLITE).expect(FORMATS)
}

/// Whole seconds from a SQLite `CURRENT_TIMESTAMP` value to now.
/// `None` when the text does not parse.
pub fn sqlite_age_secs(text: &str) -> Option<i64> {
    Some((now() - parse_sqlite(text)?).whole_seconds())
}

/// An instant as RFC 3339 with a `Z` offset: `2026-08-05T09:03:07Z`,
/// with the fraction of a second after the seconds when there is one.
/// Empty for a year outside 0 to 9999, which RFC 3339 cannot write;
/// no clock value reaches that.
pub fn rfc3339(at: UtcDateTime) -> String {
    at.format(&Rfc3339).unwrap_or_default()
}

/// An RFC 3339 instant with any offset, as another program writes one
/// (`2026-08-05T09:03:07.000Z`).
pub fn parse_rfc3339(text: &str) -> Option<UtcDateTime> {
    let at = time::OffsetDateTime::parse(text, &Rfc3339).ok()?;
    Some(at.to_utc())
}

/// An RFC 2822 date (an RSS `pubDate`, `Wed, 05 Aug 2026 09:03:07
/// -0000`) as `2026-08-05 09:03` in UTC: the upload time of a Nyaa
/// search read from its RSS, written as the results page writes it.
/// `None` when the text does not parse.
pub fn rfc2822_minute(text: &str) -> Option<String> {
    let at = time::OffsetDateTime::parse(text.trim(), &Rfc2822).ok()?;
    at.to_utc().format(MINUTE).ok()
}

/// The UTC day of an RFC 2822 date, a feed item's `pubDate`. `None` when
/// the text does not parse, and for the first day of 1970: a feed with no
/// date for an item can write zero seconds.
pub fn rfc2822_day(text: &str) -> Option<Date> {
    let at = time::OffsetDateTime::parse(text.trim(), &Rfc2822).ok()?;
    Some(at.to_utc().date()).filter(|day| *day > UtcDateTime::UNIX_EPOCH.date())
}

/// Stored seconds as `2026-08-05 09:03 UTC`.
pub fn minute_label(secs: i64) -> Option<String> {
    from_unix(secs)?.format(MINUTE_UTC).ok()
}

/// Stored seconds as `Aug 05, 2026 09:03`.
pub fn short_stamp(secs: i64) -> Option<String> {
    from_unix(secs)?.format(SHORT_STAMP).ok()
}

/// A date's month as `August 2026`.
pub fn month_label(date: Date) -> String {
    date.format(MONTH_LABEL).expect(FORMATS)
}

/// A date as `Wednesday, Aug 5`.
pub fn day_label(date: Date) -> String {
    date.format(DAY_LABEL).expect(FORMATS)
}

/// A date's month as `Aug`.
pub fn month_short(date: Date) -> String {
    date.format(MONTH_SHORT).expect(FORMATS)
}

/// A run of days as `Aug 2 – 8, 2026`. The month is said again when it
/// changes (`Aug 30 – Sep 5, 2026`) and the year when it does
/// (`Dec 27, 2026 – Jan 2, 2027`). The calendar's week heading.
pub fn day_span_label(first: Date, last: Date) -> String {
    let start = first.format(MONTH_DAY).expect(FORMATS);
    if first.year() != last.year() {
        let end = last.format(MONTH_DAY).expect(FORMATS);
        return format!("{start}, {} \u{2013} {end}, {}", first.year(), last.year());
    }
    if first.month() != last.month() {
        let end = last.format(MONTH_DAY).expect(FORMATS);
        return format!("{start} \u{2013} {end}, {}", last.year());
    }
    format!("{start} \u{2013} {}, {}", last.day(), last.year())
}

/// A date as RFC 5545's `20260805`.
pub fn ical_date(date: Date) -> String {
    date.format(ICAL_DATE).expect(FORMATS)
}

/// Stored seconds as RFC 5545's `20260805T090307Z`.
pub fn ical_utc(secs: i64) -> Option<String> {
    from_unix(secs)?.format(ICAL_UTC).ok()
}

#[cfg(test)]
mod tests {
    //! A changed string here is a change in something Ryokan writes to
    //! disk, to a feed or to another app. The expected strings are
    //! strftime's for the same patterns (noted beside each). The instant
    //! has a one-digit day, hour, minute and second, where padding shows.
    use super::*;
    use time::macros::{date, utc_datetime};

    const AT: UtcDateTime = utc_datetime!(2026-08-05 09:03:07);

    #[test]
    fn date_keeps_the_recycle_folder_shape() {
        // `%Y-%m-%d`.
        assert_eq!(format_date(date!(2026 - 08 - 05)), "2026-08-05");
        assert_eq!(format_date(date!(2026 - 12 - 31)), "2026-12-31");
        assert_eq!(parse_date("2026-08-05"), Some(date!(2026 - 08 - 05)));
        assert_eq!(parse_date(&format_date(AT.date())), Some(AT.date()));
    }

    #[test]
    fn an_instant_another_program_wrote_reads_at_any_offset() {
        for text in [
            "2026-08-05T09:03:07Z",
            "2026-08-05T09:03:07.000Z",
            "2026-08-05T11:03:07+02:00",
        ] {
            assert_eq!(parse_rfc3339(text), Some(AT), "{text}");
        }
        assert_eq!(parse_rfc3339("2026-08-05"), None);
        assert_eq!(from_unix(day_start(AT.date())).unwrap().date(), AT.date());
        assert_eq!(day_start(AT.date()) % 86_400, 0);
    }

    #[test]
    fn date_reads_what_chrono_read() {
        // One digit or two, as strftime's `%m` and `%d` read.
        assert_eq!(parse_date("2026-8-5"), Some(date!(2026 - 08 - 05)));
        assert_eq!(parse_date("2026-08-5"), Some(date!(2026 - 08 - 05)));
        for bad in [
            "",
            "garbage",
            "not-a-date",
            "2026-13-01",
            "2026-02-30",
            "2026-08",
            "2026-08-05x",
            "2026-08-05T09:03:07",
            " 2026-08-05",
            "2026/08/05",
        ] {
            assert_eq!(parse_date(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn sqlite_timestamp_round_trips() {
        // `%Y-%m-%d %H:%M:%S`, the form `CURRENT_TIMESTAMP` writes.
        assert_eq!(format_sqlite(AT), "2026-08-05 09:03:07");
        assert_eq!(parse_sqlite("2026-08-05 09:03:07"), Some(AT));
        assert_eq!(parse_sqlite(&format_sqlite(AT)), Some(AT));
        for bad in [
            "",
            "2026-08-05",
            "2026-08-05T09:03:07",
            "2026-08-05 09:03",
            "2026-08-05 09:03:07.123",
            "2026-08-05 25:03:07",
        ] {
            assert_eq!(parse_sqlite(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn sqlite_age_counts_whole_seconds_back_from_now() {
        let then = now() - time::SignedDuration::seconds(90);
        let age = sqlite_age_secs(&format_sqlite(then)).unwrap();
        assert!((90..=92).contains(&age), "{age}");
        assert_eq!(sqlite_age_secs("yesterday"), None);
    }

    #[test]
    fn rfc3339_ends_in_z() {
        assert_eq!(rfc3339(AT), "2026-08-05T09:03:07Z");
        // The boot stamp the test `AppState` carries, as Seerr reads it.
        assert_eq!(
            rfc3339(from_unix(1_704_067_200).unwrap()),
            "2024-01-01T00:00:00Z"
        );
        assert_eq!(
            rfc3339(utc_datetime!(2026-08-05 09:03:07.123456789)),
            "2026-08-05T09:03:07.123456789Z"
        );
    }

    #[test]
    fn labels_match_the_old_strftime_output() {
        let secs = AT.unix_timestamp();
        // `%Y-%m-%d %H:%M UTC`
        assert_eq!(minute_label(secs).unwrap(), "2026-08-05 09:03 UTC");
        // `%b %d, %Y %H:%M`: the day keeps its zero.
        assert_eq!(short_stamp(secs).unwrap(), "Aug 05, 2026 09:03");
        // `%B %Y`
        assert_eq!(month_label(AT.date()), "August 2026");
        // `%A, %b %-d`: the day loses its zero.
        assert_eq!(day_label(AT.date()), "Wednesday, Aug 5");
        assert_eq!(day_label(date!(2026 - 08 - 28)), "Friday, Aug 28");
        assert_eq!(month_short(AT.date()), "Aug");
        // `%Y%m%dT%H%M%SZ`
        assert_eq!(ical_utc(secs).unwrap(), "20260805T090307Z");
        assert_eq!(ical_utc(0).unwrap(), "19700101T000000Z");
        assert_eq!(ical_date(AT.date()), "20260805");
    }

    #[test]
    fn an_rss_pub_date_reads_as_a_nyaa_results_row_writes_it() {
        // Nyaa's `pubDate`: `-0000` is UTC.
        assert_eq!(
            rfc2822_minute("Wed, 05 Aug 2026 09:03:07 -0000").as_deref(),
            Some("2026-08-05 09:03")
        );
        // Another zone is turned to UTC, across midnight.
        assert_eq!(
            rfc2822_minute(" Tue, 04 Aug 2026 23:33:07 -0930 ").as_deref(),
            Some("2026-08-05 09:03")
        );
        assert_eq!(
            rfc2822_minute("Wed, 05 Aug 2026 09:03:07 GMT").as_deref(),
            Some("2026-08-05 09:03")
        );
        for bad in ["", "2026-08-05 09:03", "Wed, 32 Aug 2026 09:03:07 -0000"] {
            assert_eq!(rfc2822_minute(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn an_rss_pub_date_reads_as_its_utc_day() {
        let day = Some(date!(2026 - 08 - 05));
        assert_eq!(rfc2822_day("Wed, 05 Aug 2026 09:03:07 -0000"), day);
        assert_eq!(rfc2822_day(" Tue, 04 Aug 2026 23:33:07 -0930 "), day);
        for none in [
            "",
            "2026-08-05 09:03",
            "Wed, 32 Aug 2026 09:03:07 -0000",
            "Thu, 01 Jan 1970 00:00:00 +0000",
        ] {
            assert_eq!(rfc2822_day(none), None, "{none:?}");
        }
    }

    #[test]
    fn a_run_of_days_says_each_part_once() {
        assert_eq!(
            day_span_label(date!(2026 - 08 - 02), date!(2026 - 08 - 08)),
            "Aug 2 \u{2013} 8, 2026"
        );
        assert_eq!(
            day_span_label(date!(2026 - 08 - 30), date!(2026 - 09 - 05)),
            "Aug 30 \u{2013} Sep 5, 2026"
        );
        assert_eq!(
            day_span_label(date!(2026 - 12 - 27), date!(2027 - 01 - 02)),
            "Dec 27, 2026 \u{2013} Jan 2, 2027"
        );
    }

    #[test]
    fn stored_seconds_out_of_range_are_none() {
        assert_eq!(from_unix(0), Some(UtcDateTime::UNIX_EPOCH));
        for secs in [i64::MAX, i64::MIN] {
            assert_eq!(from_unix(secs), None);
            assert_eq!(minute_label(secs), None);
            assert_eq!(short_stamp(secs), None);
            assert_eq!(ical_utc(secs), None);
        }
    }

    #[test]
    fn today_is_the_date_of_now() {
        let before = now().date();
        let today = today();
        let after = now().date();
        assert!(today == before || today == after);
        assert!((now_unix() - now().unix_timestamp()).abs() <= 1);
    }
}

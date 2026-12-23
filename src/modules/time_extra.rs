//! Extra time helpers for unix timestamps (UTC).
//!
//! Every timestamp argument is unix seconds (`i64`, UTC). Timestamps that
//! chrono cannot represent yield `NULL`.
//!
//! Functions:
//! - `age_human(ts, now_ts)` -> `"3 days ago"`, `"in 2 hours"`, `"just now"`
//! - `weekday_name(ts)` -> English weekday name such as `"Monday"`
//! - `month_name(n)` -> English month name for `1..=12`, `NULL` otherwise
//! - `days_between(a, b)` -> whole UTC calendar days from `a` to `b`
//! - `hours_between(a, b)` -> fractional hours from `a` to `b`
//! - `seconds_between(a, b)` -> whole seconds from `a` to `b`
//! - `rrule_next(rrule, from_ts)` -> next occurrence of a simple iCalendar
//!   RRULE after `from_ts`, keeping its time of day
//! - `rrule_matches(rrule, ts)` -> 1 when the UTC date of `ts` is on the
//!   recurrence grid, else 0
//! - `quarter_end(ts)` -> last second of the quarter as `23:59:59`
//! - `first_monday(ts)` -> first Monday of the month at `00:00`
//! - `week_number(ts)` -> ISO 8601 week number (1-53)
//! - `timestamp_diff_human(a, b)` -> compact duration such as `"2h 30m"`
//!
//! RRULE support is intentionally small: only `FREQ=DAILY|WEEKLY|MONTHLY`
//! and `INTERVAL=n` (default 1) are understood; `COUNT`, `UNTIL`, `BYDAY`
//! and every other part are ignored. Occurrences live on a UTC date grid
//! anchored at 1970-01-01: daily every `n` days, weekly every `n` Mondays
//! (weeks start on Monday), monthly every `n` months on the 1st.

use crate::util::{flags, int, s};
use chrono::{DateTime, Datelike, Days, NaiveDate, Utc};

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("age_human", 2, flags(), |ctx| {
        Ok(age_human(int(ctx, 0)?, int(ctx, 1)?))
    })?;
    db.create_scalar_function("weekday_name", 1, flags(), |ctx| {
        Ok(weekday_name(int(ctx, 0)?))
    })?;
    db.create_scalar_function("month_name", 1, flags(), |ctx| Ok(month_name(int(ctx, 0)?)))?;
    db.create_scalar_function("days_between", 2, flags(), |ctx| {
        Ok(days_between(int(ctx, 0)?, int(ctx, 1)?))
    })?;
    db.create_scalar_function("hours_between", 2, flags(), |ctx| {
        Ok(hours_between(int(ctx, 0)?, int(ctx, 1)?))
    })?;
    db.create_scalar_function("seconds_between", 2, flags(), |ctx| {
        Ok(seconds_between(int(ctx, 0)?, int(ctx, 1)?))
    })?;
    db.create_scalar_function("rrule_next", 2, flags(), |ctx| {
        Ok(rrule_next(&s(ctx, 0)?, int(ctx, 1)?))
    })?;
    db.create_scalar_function("rrule_matches", 2, flags(), |ctx| {
        Ok(rrule_matches(&s(ctx, 0)?, int(ctx, 1)?))
    })?;
    db.create_scalar_function("quarter_end", 1, flags(), |ctx| {
        Ok(quarter_end(int(ctx, 0)?))
    })?;
    db.create_scalar_function("first_monday", 1, flags(), |ctx| {
        Ok(first_monday(int(ctx, 0)?))
    })?;
    db.create_scalar_function("week_number", 1, flags(), |ctx| {
        Ok(week_number(int(ctx, 0)?))
    })?;
    db.create_scalar_function("timestamp_diff_human", 2, flags(), |ctx| {
        Ok(timestamp_diff_human(int(ctx, 0)?, int(ctx, 1)?))
    })?;
    Ok(())
}

/// Unix seconds as a UTC datetime, or `None` outside chrono's range.
fn dt(ts: i64) -> Option<DateTime<Utc>> {
    DateTime::from_timestamp(ts, 0)
}

/// Date at `days` since 1970-01-01, or `None` outside chrono's range.
fn date_from_epoch_days(days: i64) -> Option<NaiveDate> {
    // 0001-01-01 is day 1 in chrono, so 1970-01-01 is day 719163.
    NaiveDate::from_num_days_from_ce_opt(i32::try_from(days.checked_add(719_163)?).ok()?)
}

/// Humanized distance between `ts` and `now_ts`, e.g. `"3 days ago"`,
/// `"in 2 hours"` or `"just now"` under a minute in either direction.
///
/// The largest sensible unit is used: years, months (30 days), weeks,
/// days, hours and minutes.
pub fn age_human(ts: i64, now_ts: i64) -> String {
    let diff = i128::from(now_ts) - i128::from(ts);
    let future = diff < 0;
    let abs = diff.unsigned_abs();
    // Descending thresholds pick the largest sensible unit; each branch
    // divides at most once.
    let (n, name) = if abs >= 31_536_000 {
        (abs / 31_536_000, "year")
    } else if abs >= 2_592_000 {
        (abs / 2_592_000, "month")
    } else if abs >= 604_800 {
        (abs / 604_800, "week")
    } else if abs >= 86_400 {
        (abs / 86_400, "day")
    } else if abs >= 3_600 {
        (abs / 3_600, "hour")
    } else if abs >= 60 {
        (abs / 60, "minute")
    } else {
        return "just now".to_string();
    };
    use std::fmt::Write as _;
    let mut out = String::with_capacity(48);
    if future {
        out.push_str("in ");
    }
    let _ = write!(out, "{n} {name}");
    if n != 1 {
        out.push('s');
    }
    if !future {
        out.push_str(" ago");
    }
    out
}

/// English weekday name of the UTC date of `ts`.
pub fn weekday_name(ts: i64) -> Option<String> {
    const NAMES: [&str; 7] = [
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
        "Sunday",
    ];
    let day = dt(ts)?.weekday().num_days_from_monday() as usize;
    Some(NAMES[day].to_string())
}

/// English month name for `1..=12`; anything else is `NULL`.
pub fn month_name(n: i64) -> Option<String> {
    const NAMES: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    if !(1..=12).contains(&n) {
        return None;
    }
    Some(NAMES[(n - 1) as usize].to_string())
}

/// Whole UTC calendar days from `a` to `b` (negative when `b` is earlier).
///
/// Each instant is floored to its UTC date, so 23:00 -> 01:00 on the next
/// day counts as one day.
pub fn days_between(a: i64, b: i64) -> i64 {
    b.div_euclid(86_400) - a.div_euclid(86_400)
}

/// Fractional hours from `a` to `b`.
pub fn hours_between(a: i64, b: i64) -> f64 {
    (i128::from(b) - i128::from(a)) as f64 / 3_600.0
}

/// Whole seconds from `a` to `b`; `NULL` on overflow.
pub fn seconds_between(a: i64, b: i64) -> Option<i64> {
    b.checked_sub(a)
}

/// Supported recurrence frequencies for the RRULE subset.
#[derive(Clone, Copy)]
enum Freq {
    Daily,
    Weekly,
    Monthly,
}

/// Parse `FREQ=...;INTERVAL=...`; unknown parts are ignored.
///
/// An optional leading `RRULE:` is accepted so a full iCalendar line works.
fn parse_rrule(rule: &str) -> Option<(Freq, i64)> {
    let body = rule.trim();
    let body = match body.get(..6) {
        Some(prefix) if prefix.eq_ignore_ascii_case("RRULE:") => body.get(6..).unwrap_or(body),
        _ => body,
    };
    let mut freq = None;
    let mut interval = 1i64;
    for part in body.split(';') {
        let (key, value) = match part.trim().split_once('=') {
            Some(kv) => kv,
            None => continue,
        };
        let key = key.trim();
        let value = value.trim();
        if key.eq_ignore_ascii_case("FREQ") {
            freq = if value.eq_ignore_ascii_case("DAILY") {
                Some(Freq::Daily)
            } else if value.eq_ignore_ascii_case("WEEKLY") {
                Some(Freq::Weekly)
            } else if value.eq_ignore_ascii_case("MONTHLY") {
                Some(Freq::Monthly)
            } else {
                return None;
            };
        } else if key.eq_ignore_ascii_case("INTERVAL") {
            let n = value.parse::<i64>().ok()?;
            if n < 1 {
                return None;
            }
            interval = n;
        }
        // COUNT, UNTIL, BYDAY, ... are deliberately ignored.
    }
    Some((freq?, interval))
}

/// Days from 1970-01-01 to `date` (negative before the epoch).
fn days_since_epoch(date: NaiveDate) -> Option<i64> {
    // NaiveDate counts days from 0001-01-01; 1970-01-01 is day 719163.
    Some(i64::from(date.num_days_from_ce()) - 719_163)
}

/// Whether `date` belongs to the recurrence grid.
fn is_occurrence_date(freq: Freq, interval: i64, date: NaiveDate) -> bool {
    match freq {
        Freq::Daily => match days_since_epoch(date) {
            Some(days) => days.rem_euclid(interval) == 0,
            None => false,
        },
        Freq::Weekly => match days_since_epoch(date) {
            Some(days) => {
                // 1970-01-01 is a Thursday: Monday is 3 days earlier.
                let shifted = days.saturating_add(3);
                shifted.rem_euclid(7) == 0 && shifted.div_euclid(7).rem_euclid(interval) == 0
            }
            None => false,
        },
        Freq::Monthly => {
            if date.day() != 1 {
                return false;
            }
            let months = (i64::from(date.year()) - 1970)
                .saturating_mul(12)
                .saturating_add(i64::from(date.month()) - 1);
            months.rem_euclid(interval) == 0
        }
    }
}

/// First grid date strictly after `date`.
fn next_occurrence_date(freq: Freq, interval: i64, date: NaiveDate) -> Option<NaiveDate> {
    match freq {
        Freq::Daily => {
            let days = days_since_epoch(date)?;
            let next = days
                .div_euclid(interval)
                .checked_add(1)?
                .checked_mul(interval)?;
            date_from_epoch_days(next)
        }
        Freq::Weekly => {
            let days = days_since_epoch(date)?;
            let monday = days.checked_sub(i64::from(date.weekday().num_days_from_monday()))?;
            // The original implementation rejected a Monday outside chrono's
            // range; keep that contract even though the next one may fit.
            date_from_epoch_days(monday)?;
            let week = monday.saturating_add(3).div_euclid(7);
            let next = week
                .div_euclid(interval)
                .checked_add(1)?
                .checked_mul(interval)?;
            // 1969-12-29 is the Monday of the epoch week (-3 days).
            date_from_epoch_days(next.checked_mul(7)?.checked_sub(3)?)
        }
        Freq::Monthly => {
            let months = (i64::from(date.year()) - 1970)
                .checked_mul(12)?
                .checked_add(i64::from(date.month()) - 1)?;
            let next = months
                .div_euclid(interval)
                .checked_add(1)?
                .checked_mul(interval)?;
            let year = i32::try_from(next.div_euclid(12)).ok()?.checked_add(1970)?;
            let month = u32::try_from(next.rem_euclid(12)).ok()?.checked_add(1)?;
            NaiveDate::from_ymd_opt(year, month, 1)
        }
    }
}

/// Next occurrence of `rrule` strictly after `from_ts`.
///
/// The time of day of `from_ts` is kept; only the date moves forward to the
/// next point of the recurrence grid.
pub fn rrule_next(rrule: &str, from_ts: i64) -> Option<i64> {
    let (freq, interval) = parse_rrule(rrule)?;
    let from = dt(from_ts)?;
    let date = next_occurrence_date(freq, interval, from.date_naive())?;
    days_since_epoch(date)?
        .checked_mul(86_400)?
        .checked_add(from_ts.rem_euclid(86_400))
}

/// 1 when the UTC date of `ts` is on the recurrence grid, else 0.
///
/// The time of day is ignored, so any instant on a matching date counts.
pub fn rrule_matches(rrule: &str, ts: i64) -> Option<i64> {
    let (freq, interval) = parse_rrule(rrule)?;
    let date = dt(ts)?.date_naive();
    Some(i64::from(is_occurrence_date(freq, interval, date)))
}

/// Last second (`23:59:59` UTC) of the calendar quarter containing `ts`.
pub fn quarter_end(ts: i64) -> Option<i64> {
    let d = dt(ts)?;
    let month = ((d.month() - 1) / 3) * 3 + 3;
    let day = if month == 3 || month == 12 { 31 } else { 30 };
    let last = NaiveDate::from_ymd_opt(d.year(), month, day)?;
    // Keep the original contract: the next quarter start must be representable.
    last.checked_add_days(Days::new(1))?;
    days_since_epoch(last)?
        .checked_mul(86_400)?
        .checked_add(86_399)
}

/// First Monday of the month containing `ts`, at `00:00` UTC.
pub fn first_monday(ts: i64) -> Option<i64> {
    let d = dt(ts)?;
    let day = ts.div_euclid(86_400);
    let first = day.checked_sub(i64::from(d.day()) - 1)?;
    // 1970-01-01 is a Thursday, three days after Monday.
    let offset = first.saturating_add(3).rem_euclid(7);
    let advance = if offset == 0 { 0 } else { 7 - offset };
    first.checked_add(advance)?.checked_mul(86_400)
}

/// ISO 8601 week number (1-53) of the UTC date of `ts`.
pub fn week_number(ts: i64) -> Option<i64> {
    Some(i64::from(dt(ts)?.iso_week().week()))
}

/// Compact humanized duration from `a` to `b` using at most two units,
/// e.g. `"2h 30m"`, `"1d 4h"`, `"-15m"` or `"0s"`.
pub fn timestamp_diff_human(a: i64, b: i64) -> String {
    use std::fmt::Write as _;

    let diff = i128::from(b) - i128::from(a);
    if diff == 0 {
        return "0s".to_string();
    }
    let mut out = String::with_capacity(32);
    if diff < 0 {
        out.push('-');
    }
    let mut rest = diff.unsigned_abs();
    let mut parts = 0u32;
    for (size, suffix) in [(86_400u128, "d"), (3_600, "h"), (60, "m"), (1, "s")] {
        let n = rest / size;
        if n > 0 {
            if parts > 0 {
                out.push(' ');
            }
            let _ = write!(out, "{n}{suffix}");
            rest %= size;
            parts += 1;
            if parts == 2 {
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn setup() -> rusqlite::Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    fn int_at(db: &Connection, sql: &str) -> rusqlite::Result<Option<i64>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn text_at(db: &Connection, sql: &str) -> rusqlite::Result<Option<String>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn real_at(db: &Connection, sql: &str) -> rusqlite::Result<Option<f64>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    #[test]
    fn names_and_human_labels() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text_at(
                &db,
                "select weekday_name(cast(strftime('%s','2026-12-18') as integer))"
            )?,
            Some("Friday".to_string())
        );
        assert_eq!(
            text_at(
                &db,
                "select weekday_name(cast(strftime('%s','2026-12-21') as integer))"
            )?,
            Some("Monday".to_string())
        );
        assert_eq!(
            text_at(&db, "select weekday_name(9223372036854775807)")?,
            None
        );
        assert_eq!(
            text_at(&db, "select month_name(1)")?,
            Some("January".to_string())
        );
        assert_eq!(
            text_at(&db, "select month_name(12)")?,
            Some("December".to_string())
        );
        assert_eq!(text_at(&db, "select month_name(0)")?, None);
        assert_eq!(text_at(&db, "select month_name(13)")?, None);
        assert_eq!(
            text_at(&db, "select age_human(1000, 1000 + 3 * 86400)")?,
            Some("3 days ago".to_string())
        );
        assert_eq!(
            text_at(&db, "select age_human(1000, 1000 - 7200)")?,
            Some("in 2 hours".to_string())
        );
        assert_eq!(
            text_at(&db, "select age_human(1000, 1030)")?,
            Some("just now".to_string())
        );
        assert_eq!(
            text_at(&db, "select age_human(1000, 1000 + 604800)")?,
            Some("1 week ago".to_string())
        );
        assert_eq!(
            text_at(&db, "select timestamp_diff_human(0, 9000)")?,
            Some("2h 30m".to_string())
        );
        assert_eq!(
            text_at(&db, "select timestamp_diff_human(9000, 0)")?,
            Some("-2h 30m".to_string())
        );
        assert_eq!(
            text_at(&db, "select timestamp_diff_human(0, 0)")?,
            Some("0s".to_string())
        );
        assert_eq!(
            text_at(&db, "select timestamp_diff_human(0, 90061)")?,
            Some("1d 1h".to_string())
        );
        Ok(())
    }

    #[test]
    fn spans_between_timestamps() -> rusqlite::Result<()> {
        let db = setup()?;
        let late = "cast(strftime('%s','2026-12-18 23:00:00') as integer)";
        let early = "cast(strftime('%s','2026-12-19 01:00:00') as integer)";
        assert_eq!(
            int_at(&db, &format!("select days_between({late}, {early})"))?,
            Some(1)
        );
        assert_eq!(
            int_at(&db, &format!("select days_between({early}, {late})"))?,
            Some(-1)
        );
        assert_eq!(
            int_at(&db, &format!("select days_between({late}, {late})"))?,
            Some(0)
        );
        assert_eq!(int_at(&db, "select seconds_between(10, 5)")?, Some(-5));
        assert_eq!(
            int_at(&db, "select seconds_between(0, 86400)")?,
            Some(86400)
        );
        assert_eq!(
            int_at(
                &db,
                "select seconds_between(-9223372036854775807 - 1, 9223372036854775807)"
            )?,
            None
        );
        assert_eq!(real_at(&db, "select hours_between(0, 9000)")?, Some(2.5));
        assert_eq!(real_at(&db, "select hours_between(0, -3600)")?, Some(-1.0));
        Ok(())
    }

    #[test]
    fn calendar_boundaries() -> rusqlite::Result<()> {
        let db = setup()?;
        let q2 = "cast(strftime('%s','2024-05-17 10:00:00') as integer)";
        assert_eq!(
            text_at(
                &db,
                &format!("select datetime(quarter_end({q2}), 'unixepoch')")
            )?,
            Some("2024-06-30 23:59:59".to_string())
        );
        assert_eq!(
            text_at(
                &db,
                "select datetime(quarter_end(cast(strftime('%s','2024-01-01') as integer)), 'unixepoch')"
            )?,
            Some("2024-03-31 23:59:59".to_string())
        );
        assert_eq!(
            text_at(
                &db,
                "select datetime(quarter_end(cast(strftime('%s','2024-12-31 23:00:00') as integer)), 'unixepoch')"
            )?,
            Some("2024-12-31 23:59:59".to_string())
        );
        assert_eq!(
            int_at(&db, "select quarter_end(9223372036854775807)")?,
            None
        );
        assert_eq!(
            text_at(
                &db,
                "select datetime(first_monday(cast(strftime('%s','2024-05-17') as integer)), 'unixepoch')"
            )?,
            Some("2024-05-06 00:00:00".to_string())
        );
        assert_eq!(
            text_at(
                &db,
                "select datetime(first_monday(cast(strftime('%s','2024-01-15') as integer)), 'unixepoch')"
            )?,
            Some("2024-01-01 00:00:00".to_string())
        );
        assert_eq!(
            text_at(
                &db,
                "select datetime(first_monday(cast(strftime('%s','2024-06-10') as integer)), 'unixepoch')"
            )?,
            Some("2024-06-03 00:00:00".to_string())
        );
        assert_eq!(
            int_at(
                &db,
                "select week_number(cast(strftime('%s','2026-12-18') as integer))"
            )?,
            Some(51)
        );
        assert_eq!(
            int_at(
                &db,
                "select week_number(cast(strftime('%s','2027-01-01') as integer))"
            )?,
            Some(53)
        );
        assert_eq!(
            int_at(
                &db,
                "select week_number(cast(strftime('%s','2024-01-01') as integer))"
            )?,
            Some(1)
        );
        assert_eq!(
            int_at(&db, "select week_number(9223372036854775807)")?,
            None
        );
        Ok(())
    }

    #[test]
    fn rrule_subset_walks_the_epoch_grid() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            int_at(&db, "select rrule_next('FREQ=DAILY', 0)")?,
            Some(86400)
        );
        assert_eq!(
            int_at(&db, "select rrule_next('FREQ=DAILY;INTERVAL=2', 0)")?,
            Some(2 * 86400)
        );
        // Weekly occurrences are Mondays: 1970-01-01 is a Thursday.
        assert_eq!(
            int_at(&db, "select rrule_next('FREQ=WEEKLY', 0)")?,
            Some(4 * 86400)
        );
        assert_eq!(
            int_at(&db, "select rrule_next('FREQ=MONTHLY', 15 * 86400)")?,
            Some(31 * 86400)
        );
        // The time of day is kept, and a leading RRULE: prefix is accepted.
        assert_eq!(
            int_at(
                &db,
                "select rrule_next('RRULE:freq=monthly', 15 * 86400 + 9 * 3600)"
            )?,
            Some(31 * 86400 + 9 * 3600)
        );
        // Malformed rules and out-of-range timestamps yield NULL.
        assert_eq!(int_at(&db, "select rrule_next('FREQ=YEARLY', 0)")?, None);
        assert_eq!(
            int_at(&db, "select rrule_next('FREQ=DAILY;INTERVAL=0', 0)")?,
            None
        );
        assert_eq!(int_at(&db, "select rrule_next('', 0)")?, None);
        assert_eq!(
            int_at(&db, "select rrule_next('FREQ=DAILY', 9223372036854775807)")?,
            None
        );

        assert_eq!(
            int_at(&db, "select rrule_matches('FREQ=DAILY', 0)")?,
            Some(1)
        );
        // The time of day is ignored when matching.
        assert_eq!(
            int_at(&db, "select rrule_matches('FREQ=DAILY', 1)")?,
            Some(1)
        );
        assert_eq!(
            int_at(
                &db,
                "select rrule_matches('FREQ=DAILY;INTERVAL=2', 2 * 86400)"
            )?,
            Some(1)
        );
        assert_eq!(
            int_at(&db, "select rrule_matches('FREQ=DAILY;INTERVAL=2', 86400)")?,
            Some(0)
        );
        // Weekly occurrences are Mondays, monthly ones are the 1st.
        assert_eq!(
            int_at(&db, "select rrule_matches('FREQ=WEEKLY', 4 * 86400)")?,
            Some(1)
        );
        assert_eq!(
            int_at(&db, "select rrule_matches('FREQ=WEEKLY', 0)")?,
            Some(0)
        );
        assert_eq!(
            int_at(
                &db,
                "select rrule_matches('FREQ=MONTHLY;INTERVAL=3', 90 * 86400)"
            )?,
            Some(1)
        );
        assert_eq!(
            int_at(
                &db,
                "select rrule_matches('FREQ=MONTHLY;INTERVAL=3', 31 * 86400)"
            )?,
            Some(0)
        );
        assert_eq!(
            int_at(
                &db,
                "select rrule_matches('FREQ=DAILY', 9223372036854775807)"
            )?,
            None
        );
        Ok(())
    }
}

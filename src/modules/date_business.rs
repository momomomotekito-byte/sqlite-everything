//! Business-day and calendar helpers for unix timestamps (UTC).
//!
//! Every timestamp argument is unix seconds (`i64`, UTC). Timestamps that
//! chrono cannot represent yield `NULL`. Text results use ISO 8601:
//! `YYYY-MM-DD` for dates and `YYYY-Www` for ISO week numbers.
//!
//! Functions:
//! - `is_business_day(ts)` -> 1 on Monday-Friday, 0 otherwise
//! - `next_business_day(ts)` -> 00:00 UTC of the first business day strictly
//!   after the day containing `ts` (Friday, Saturday and Sunday all roll to
//!   Monday)
//! - `add_business_days(ts, n)` -> `ts` shifted by `n` business days
//!   (negative allowed), keeping the time of day; `n = 0` is the identity,
//!   and a weekend start treats the nearest business day in the direction
//!   of travel as the first one
//! - `business_days_between(a, b)` -> number of Monday-Friday dates in the
//!   inclusive range `[a, b]`; `NULL` when the date of `a` is after the date
//!   of `b`
//! - `easter_date(year)` -> Gregorian Easter Sunday as `YYYY-MM-DD`
//!   (Anonymous Gregorian algorithm, years 1-9999)
//! - `iso_week(ts)` -> ISO 8601 week such as `2026-W51`
//! - `quarter_of_year(ts)` -> calendar quarter `1`-`4`
//! - `fiscal_year(ts, start_month)` -> fiscal year label (the calendar year in
//!   which the fiscal year starts); `start_month` must be `1`-`12`
//! - `next_n_business_days(ts, n)` -> the next `n` business dates after the
//!   day of `ts` joined by `|` as `YYYY-MM-DD`; `n = 0` is the empty string,
//!   `n < 0` or `n > 10000` is `NULL`
//! - `business_date_add_months(ts, n)` -> `n` months later (earlier when
//!   negative), clamped to the target month's end and snapped to a business
//!   day in the direction of travel; keeps the time of day, `n = 0` is the
//!   identity
//! - `is_leap_year_ts(ts)` -> 1 when the UTC year of `ts` is a leap year
//! - `business_days_in_month(ts)` -> number of Monday-Friday dates in the UTC
//!   month containing `ts`
//!
//! All weekday math works on unix day numbers (`ts.div_euclid(86400)`)
//! instead of materialising a `NaiveDate` per call; 1970-01-01 (day 0) was a
//! Thursday. chrono is only consulted to decide whether a day number is
//! representable, and that check has a fast path for the whole modern range.

use crate::util::{flags, int};
use chrono::{DateTime, Datelike, NaiveDate, Utc};

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("is_business_day", 1, flags(), |ctx| {
        Ok(is_business_day(int(ctx, 0)?))
    })?;
    db.create_scalar_function("next_business_day", 1, flags(), |ctx| {
        Ok(next_business_day(int(ctx, 0)?))
    })?;
    db.create_scalar_function("add_business_days", 2, flags(), |ctx| {
        Ok(add_business_days(int(ctx, 0)?, int(ctx, 1)?))
    })?;
    db.create_scalar_function("business_days_between", 2, flags(), |ctx| {
        Ok(business_days_between(int(ctx, 0)?, int(ctx, 1)?))
    })?;
    db.create_scalar_function("easter_date", 1, flags(), |ctx| {
        Ok(easter_date(int(ctx, 0)?))
    })?;
    db.create_scalar_function("iso_week", 1, flags(), |ctx| Ok(iso_week(int(ctx, 0)?)))?;
    db.create_scalar_function("quarter_of_year", 1, flags(), |ctx| {
        Ok(quarter_of_year(int(ctx, 0)?))
    })?;
    db.create_scalar_function("fiscal_year", 2, flags(), |ctx| {
        Ok(fiscal_year(int(ctx, 0)?, int(ctx, 1)?))
    })?;
    db.create_scalar_function("next_n_business_days", 2, flags(), |ctx| {
        Ok(next_n_business_days(int(ctx, 0)?, int(ctx, 1)?))
    })?;
    db.create_scalar_function("business_date_add_months", 2, flags(), |ctx| {
        Ok(business_date_add_months(int(ctx, 0)?, int(ctx, 1)?))
    })?;
    db.create_scalar_function("is_leap_year_ts", 1, flags(), |ctx| {
        Ok(is_leap_year_ts(int(ctx, 0)?))
    })?;
    db.create_scalar_function("business_days_in_month", 1, flags(), |ctx| {
        Ok(business_days_in_month(int(ctx, 0)?))
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Day-number core
// ---------------------------------------------------------------------------

/// Seconds per day; every timestamp is split into days + time of day.
const SECONDS_PER_DAY: i64 = 86_400;

/// Days from 0001-01-01 to 1970-01-01 (chrono's `UNIX_EPOCH_DAY`).
const UNIX_EPOCH_CE_DAYS: i64 = 719_163;

/// About 260k years of days, strictly inside chrono's range (which reaches
/// roughly -262143-01-01 to +262142-12-31). Any day number within this many
/// days of the epoch is representable, so the common case never touches
/// chrono.
const FAST_DAY_LIMIT: i64 = 95_000_000;

/// True when chrono can represent the given unix day number.
#[inline]
fn date_in_range(days: i64) -> bool {
    if days.unsigned_abs() <= FAST_DAY_LIMIT as u64 {
        return true;
    }
    days.checked_add(UNIX_EPOCH_CE_DAYS)
        .and_then(|ce| i32::try_from(ce).ok())
        .and_then(NaiveDate::from_num_days_from_ce_opt)
        .is_some()
}

/// Monday-based weekday of a unix day number (0 = Monday, 6 = Sunday).
/// 1970-01-01 was a Thursday. Callers pass chrono-scale day numbers, so the
/// `+ 3` cannot overflow.
#[inline]
fn weekday_from_days(days: i64) -> i64 {
    (days + 3).rem_euclid(7)
}

#[inline]
fn is_weekday_days(days: i64) -> bool {
    weekday_from_days(days) < 5
}

/// First weekday strictly after `days`.
#[inline]
fn next_weekday_days(days: i64) -> Option<i64> {
    let step = match weekday_from_days(days) {
        0..=3 => 1, // Monday-Thursday
        4 => 3,     // Friday -> Monday
        5 => 2,     // Saturday -> Monday
        _ => 1,     // Sunday -> Monday
    };
    days.checked_add(step)
}

/// Last weekday strictly before `days`.
#[inline]
fn prev_weekday_days(days: i64) -> Option<i64> {
    let step = match weekday_from_days(days) {
        1..=4 => 1, // Tuesday-Friday
        0 => 3,     // Monday -> Friday
        6 => 2,     // Sunday -> Friday
        _ => 1,     // Saturday -> Friday
    };
    days.checked_sub(step)
}

/// Gregorian (year, month, day) of a unix day number.
///
/// Howard Hinnant's `civil_from_days`, using unsigned math wherever the value
/// is known to be non-negative (unsigned constant division has no sign
/// fix-up). Callers pass a day number accepted by `date_in_range`.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days as i32 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u32; // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i32 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11], March-based
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    ((y + (m <= 2) as i32) as i64, m as i64, d as i64)
}

/// Gregorian (year, month) of a unix day number; skips the day computation
/// when callers only need the calendar position. Same algorithm as
/// `civil_from_days`.
fn year_month_from_days(days: i64) -> (i64, i64) {
    let z = days as i32 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i32 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    ((y + (m <= 2) as i32) as i64, m as i64)
}

/// Gregorian year of a unix day number (March-based day 306+ means Jan/Feb,
/// which belong to the next calendar year).
fn year_from_days(days: i64) -> i64 {
    let z = days as i32 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i32 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    (y + (doy >= 306) as i32) as i64
}

/// Inverse of `civil_from_days`: unix day number of a Gregorian date.
///
/// Callers keep `year` inside (or just around) chrono's range, so the
/// unsigned intermediates cannot overflow.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = (year - (month <= 2) as i64) as i32;
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u32; // [0, 399]
    let mp = (if month > 2 { month - 3 } else { month + 9 }) as u32; // [0, 11]
    let doy = (153 * mp + 2) / 5 + day as u32 - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era as i64 * 146_097 + doe as i64 - 719_468
}

#[inline]
fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// UTC date of a unix timestamp, or `None` when out of chrono's range.
fn to_date(ts: i64) -> Option<NaiveDate> {
    DateTime::<Utc>::from_timestamp(ts, 0).map(|dt| dt.date_naive())
}

/// Append `year-month-day` exactly like chrono's `%Y-%m-%d`, including the
/// leading `-` for negative years and the `+` sign above year 9999.
fn push_ymd(out: &mut String, year: i64, month: i64, day: i64) {
    if (0..10_000).contains(&year) {
        let (y, m, d) = (year as u32, month as u32, day as u32);
        out.push((b'0' + (y / 1000) as u8) as char);
        out.push((b'0' + (y / 100 % 10) as u8) as char);
        out.push((b'0' + (y / 10 % 10) as u8) as char);
        out.push((b'0' + (y % 10) as u8) as char);
        out.push('-');
        out.push((b'0' + (m / 10) as u8) as char);
        out.push((b'0' + (m % 10) as u8) as char);
        out.push('-');
        out.push((b'0' + (d / 10) as u8) as char);
        out.push((b'0' + (d % 10) as u8) as char);
    } else {
        use std::fmt::Write as _;
        let _ = if year < 0 {
            write!(out, "-{:04}-{:02}-{:02}", year.unsigned_abs(), month, day)
        } else {
            write!(out, "+{}-{:02}-{:02}", year, month, day)
        };
    }
}

// ---------------------------------------------------------------------------
// SQL functions
// ---------------------------------------------------------------------------

/// 1 on Monday-Friday, 0 otherwise.
pub fn is_business_day(ts: i64) -> Option<i64> {
    let days = ts.div_euclid(SECONDS_PER_DAY);
    if !date_in_range(days) {
        return None;
    }
    Some(if is_weekday_days(days) { 1 } else { 0 })
}

/// 00:00 UTC of the first business day strictly after the day of `ts`.
pub fn next_business_day(ts: i64) -> Option<i64> {
    let days = ts.div_euclid(SECONDS_PER_DAY);
    if !date_in_range(days) {
        return None;
    }
    let next = next_weekday_days(days)?;
    if !date_in_range(next) {
        return None;
    }
    next.checked_mul(SECONDS_PER_DAY)
}

/// Shift a unix day number by `n` business days.
///
/// For a weekend start, the nearest business day in the direction of travel
/// is the first one. Whole weeks are applied in one step, so the cost is
/// independent of `n`.
fn shift_business_days(days: i64, n: i64) -> Option<i64> {
    if n == 0 {
        return Some(days);
    }
    let forward = n > 0;
    let mut day = days;
    let mut left = if forward { n } else { n.checked_neg()? };
    if !is_weekday_days(day) {
        day = if forward {
            next_weekday_days(day)?
        } else {
            prev_weekday_days(day)?
        };
        left -= 1;
        if left == 0 {
            return Some(day);
        }
    }
    let weeks = left / 5;
    let rem = left % 5;
    let weekday = weekday_from_days(day);
    let whole_weeks = weeks.checked_mul(7)?;
    if forward {
        // `rem` more weekdays from `weekday`, skipping at most one weekend.
        let extra = rem + 2 * ((weekday + rem) / 5);
        day.checked_add(whole_weeks)?.checked_add(extra)
    } else {
        let extra = rem + 2 * (((4 - weekday) + rem) / 5);
        day.checked_sub(whole_weeks)?.checked_sub(extra)
    }
}

/// Shift a timestamp by `n` business days, keeping the time of day.
pub fn add_business_days(ts: i64, n: i64) -> Option<i64> {
    let days = ts.div_euclid(SECONDS_PER_DAY);
    if !date_in_range(days) {
        return None;
    }
    if n == 0 {
        return Some(ts);
    }
    let time_of_day = ts.rem_euclid(SECONDS_PER_DAY);
    let shifted = shift_business_days(days, n)?;
    if !date_in_range(shifted) {
        return None;
    }
    shifted
        .checked_mul(SECONDS_PER_DAY)?
        .checked_add(time_of_day)
}

/// Number of weekdays in the inclusive date range `[a, b]`.
pub fn business_days_between(a: i64, b: i64) -> Option<i64> {
    let start = a.div_euclid(SECONDS_PER_DAY);
    let end = b.div_euclid(SECONDS_PER_DAY);
    if !date_in_range(start) || !date_in_range(end) || start > end {
        return None;
    }
    let total = end - start;
    let weeks = total / 7;
    let rem = total % 7;
    let mut count = weeks * 5;
    let first = weekday_from_days(start);
    for i in 0..=rem {
        if (first + i) % 7 < 5 {
            count += 1;
        }
    }
    Some(count)
}

/// Gregorian Easter Sunday as `YYYY-MM-DD` (Anonymous Gregorian algorithm).
pub fn easter_date(year: i64) -> Option<String> {
    if !(1..=9999).contains(&year) {
        return None;
    }
    let a = year % 19;
    let b = year / 100;
    let c = year % 100;
    let d = b / 4;
    let e = b % 4;
    let f = (b + 8) / 25;
    let g = (b - f + 1) / 3;
    let h = (19 * a + b - d - g + 15) % 30;
    let i = c / 4;
    let k = c % 4;
    let l = (32 + 2 * e + 2 * i - h - k) % 7;
    let m = (a + 11 * h + 22 * l) / 451;
    let month = (h + l - 7 * m + 114) / 31;
    let day = (h + l - 7 * m + 114) % 31 + 1;
    // The algorithm always lands in March or April for 1..=9999; this guard
    // keeps the old "invalid date -> NULL" contract without any cost.
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    let mut out = String::with_capacity(10);
    push_ymd(&mut out, year, month, day);
    Some(out)
}

/// ISO 8601 week of a timestamp, e.g. `2026-W51`.
pub fn iso_week(ts: i64) -> Option<String> {
    let week = to_date(ts)?.iso_week();
    let year = week.year();
    let mut out = String::with_capacity(9);
    if year < 0 {
        out.push('-');
        push_pad(&mut out, year.unsigned_abs() as u64, 3);
    } else {
        push_pad(&mut out, year as u64, 4);
    }
    out.push_str("-W");
    push_pad(&mut out, week.week() as u64, 2);
    Some(out)
}

/// Push `value` in decimal, zero padded to at least `width` digits.
fn push_pad(out: &mut String, value: u64, width: usize) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    let mut v = value;
    loop {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    while buf.len() - i < width {
        i -= 1;
        buf[i] = b'0';
    }
    for &b in &buf[i..] {
        out.push(b as char);
    }
}

/// Calendar quarter (1-4) of the UTC date of `ts`.
pub fn quarter_of_year(ts: i64) -> Option<i64> {
    let days = ts.div_euclid(SECONDS_PER_DAY);
    if !date_in_range(days) {
        return None;
    }
    let (_, month) = year_month_from_days(days);
    Some((month - 1) / 3 + 1)
}

/// Fiscal year containing `ts` when the fiscal year starts in `start_month`.
///
/// The label is the calendar year in which the fiscal year starts, so an
/// April start maps 2026-12-18 to 2026 and 2027-01-05 to 2026. `start_month`
/// must be 1-12; anything else yields `NULL`.
pub fn fiscal_year(ts: i64, start_month: i64) -> Option<i64> {
    if !(1..=12).contains(&start_month) {
        return None;
    }
    let days = ts.div_euclid(SECONDS_PER_DAY);
    if !date_in_range(days) {
        return None;
    }
    let (year, month) = year_month_from_days(days);
    Some(if month >= start_month { year } else { year - 1 })
}

/// Upper bound for `next_n_business_days` to keep the result string bounded.
const MAX_NEXT_BUSINESS_DAYS: i64 = 10_000;

/// The next `n` business dates after the day of `ts`, joined by `|`.
///
/// Returns the empty string for `n = 0`, and `NULL` for `n < 0`,
/// `n > 10000` or timestamps outside chrono's range.
pub fn next_n_business_days(ts: i64, n: i64) -> Option<String> {
    if !(0..=MAX_NEXT_BUSINESS_DAYS).contains(&n) {
        return None;
    }
    let days = ts.div_euclid(SECONDS_PER_DAY);
    if !date_in_range(days) {
        return None;
    }
    let mut out = String::with_capacity(n as usize * 14);
    let mut day = days;
    for i in 0..n {
        day = next_weekday_days(day)?;
        if !date_in_range(day) {
            return None;
        }
        if i > 0 {
            out.push('|');
        }
        let (year, month, d) = civil_from_days(day);
        push_ymd(&mut out, year, month, d);
    }
    Some(out)
}

/// Add `n` months and snap the result to a business day.
///
/// The day is clamped to the end of the target month (2026-01-31 + 1 month is
/// 2026-02-28), then a weekend date moves to the nearest weekday in the
/// direction of travel. The time of day is kept; `n = 0` is the identity.
pub fn business_date_add_months(ts: i64, n: i64) -> Option<i64> {
    let days = ts.div_euclid(SECONDS_PER_DAY);
    if !date_in_range(days) {
        return None;
    }
    if n == 0 {
        return Some(ts);
    }
    let time_of_day = ts.rem_euclid(SECONDS_PER_DAY);
    let (year, month, day) = civil_from_days(days);
    let total = year
        .checked_mul(12)?
        .checked_add(month - 1)?
        .checked_add(n)?;
    let new_year = total.div_euclid(12);
    let new_month = total.rem_euclid(12) + 1;
    // Far outside chrono's range: reject before the day math can overflow.
    if new_year.unsigned_abs() > 300_000 {
        return None;
    }
    let new_day = day.min(days_in_month(new_year, new_month));
    let mut shifted = days_from_civil(new_year, new_month, new_day);
    // Match the old chrono behaviour: an out-of-range month shift is NULL
    // even when snapping would move back into range.
    if !date_in_range(shifted) {
        return None;
    }
    if !is_weekday_days(shifted) {
        shifted = if n > 0 {
            next_weekday_days(shifted)?
        } else {
            prev_weekday_days(shifted)?
        };
    }
    if !date_in_range(shifted) {
        return None;
    }
    shifted
        .checked_mul(SECONDS_PER_DAY)?
        .checked_add(time_of_day)
}

/// 1 when the UTC year of `ts` is a leap year, 0 otherwise.
pub fn is_leap_year_ts(ts: i64) -> Option<i64> {
    let days = ts.div_euclid(SECONDS_PER_DAY);
    if !date_in_range(days) {
        return None;
    }
    let year = year_from_days(days);
    Some(if is_leap_year(year) { 1 } else { 0 })
}

/// Number of Monday-Friday dates in the UTC month containing `ts`.
pub fn business_days_in_month(ts: i64) -> Option<i64> {
    let days = ts.div_euclid(SECONDS_PER_DAY);
    if !date_in_range(days) {
        return None;
    }
    let (year, month, _) = civil_from_days(days);
    let first = days_from_civil(year, month, 1);
    let last = days_from_civil(year, month, days_in_month(year, month));
    business_days_between(
        first.checked_mul(SECONDS_PER_DAY)?,
        last.checked_mul(SECONDS_PER_DAY)?,
    )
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

    #[test]
    fn is_business_day_accepts_weekdays_only() -> rusqlite::Result<()> {
        let db = setup()?;
        // 2026-12-18 is a Friday.
        let fri = "select is_business_day(cast(strftime('%s','2026-12-18') as integer))";
        let sat = "select is_business_day(cast(strftime('%s','2026-12-19') as integer))";
        let sun = "select is_business_day(cast(strftime('%s','2026-12-20') as integer))";
        let mon = "select is_business_day(cast(strftime('%s','2026-12-21') as integer))";
        assert_eq!(int_at(&db, fri)?, Some(1));
        assert_eq!(int_at(&db, sat)?, Some(0));
        assert_eq!(int_at(&db, sun)?, Some(0));
        assert_eq!(int_at(&db, mon)?, Some(1));
        // Out-of-range timestamps yield NULL.
        assert_eq!(
            int_at(&db, "select is_business_day(9223372036854775807)")?,
            None
        );
        Ok(())
    }

    #[test]
    fn next_business_day_rolls_over_the_weekend() -> rusqlite::Result<()> {
        let db = setup()?;
        let fri_noon = "select datetime(next_business_day(cast(strftime('%s','2026-12-18 12:00:00') as integer)), 'unixepoch')";
        let sat = "select datetime(next_business_day(cast(strftime('%s','2026-12-19') as integer)), 'unixepoch')";
        assert_eq!(
            text_at(&db, fri_noon)?,
            Some("2026-12-21 00:00:00".to_string())
        );
        assert_eq!(text_at(&db, sat)?, Some("2026-12-21 00:00:00".to_string()));
        Ok(())
    }

    #[test]
    fn add_business_days_keeps_time_and_handles_negatives() -> rusqlite::Result<()> {
        let db = setup()?;
        let fri_plus_one = "select datetime(add_business_days(cast(strftime('%s','2026-12-18 15:30:00') as integer), 1), 'unixepoch')";
        let mon_minus_one = "select datetime(add_business_days(cast(strftime('%s','2026-12-21 09:00:00') as integer), -1), 'unixepoch')";
        let sat_plus_one = "select datetime(add_business_days(cast(strftime('%s','2026-12-19 08:00:00') as integer), 1), 'unixepoch')";
        assert_eq!(
            text_at(&db, fri_plus_one)?,
            Some("2026-12-21 15:30:00".to_string())
        );
        assert_eq!(
            text_at(&db, mon_minus_one)?,
            Some("2026-12-18 09:00:00".to_string())
        );
        assert_eq!(
            text_at(&db, sat_plus_one)?,
            Some("2026-12-21 08:00:00".to_string())
        );
        // n = 0 is the identity.
        assert_eq!(
            int_at(&db, "select add_business_days(1700000000, 0)")?,
            Some(1700000000)
        );
        Ok(())
    }

    #[test]
    fn business_days_between_counts_inclusively() -> rusqlite::Result<()> {
        let db = setup()?;
        let mon_to_fri = "select business_days_between(cast(strftime('%s','2026-12-14') as integer), cast(strftime('%s','2026-12-18') as integer))";
        let fri_to_mon = "select business_days_between(cast(strftime('%s','2026-12-18') as integer), cast(strftime('%s','2026-12-21') as integer))";
        let reversed = "select business_days_between(cast(strftime('%s','2026-12-21') as integer), cast(strftime('%s','2026-12-18') as integer))";
        assert_eq!(int_at(&db, mon_to_fri)?, Some(5));
        assert_eq!(int_at(&db, fri_to_mon)?, Some(2));
        assert_eq!(int_at(&db, reversed)?, None);
        Ok(())
    }

    #[test]
    fn easter_date_matches_known_years() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text_at(&db, "select easter_date(2024)")?,
            Some("2024-03-31".to_string())
        );
        assert_eq!(
            text_at(&db, "select easter_date(2025)")?,
            Some("2025-04-20".to_string())
        );
        assert_eq!(
            text_at(&db, "select easter_date(2026)")?,
            Some("2026-04-05".to_string())
        );
        assert_eq!(text_at(&db, "select easter_date(0)")?, None);
        Ok(())
    }

    #[test]
    fn iso_week_handles_year_boundaries() -> rusqlite::Result<()> {
        let db = setup()?;
        let dec18 = "select iso_week(cast(strftime('%s','2026-12-18') as integer))";
        let jan01 = "select iso_week(cast(strftime('%s','2027-01-01') as integer))";
        assert_eq!(text_at(&db, dec18)?, Some("2026-W51".to_string()));
        // 2027-01-01 still belongs to the last ISO week of 2026.
        assert_eq!(text_at(&db, jan01)?, Some("2026-W53".to_string()));
        assert_eq!(text_at(&db, "select iso_week(9223372036854775807)")?, None);
        Ok(())
    }

    #[test]
    fn add_business_days_rejects_out_of_range_inputs() -> rusqlite::Result<()> {
        let db = setup()?;
        // Out-of-range timestamps and huge shifts yield NULL, never panic.
        assert_eq!(
            int_at(&db, "select add_business_days(9223372036854775807, 1)")?,
            None
        );
        assert_eq!(
            int_at(
                &db,
                "select add_business_days(-9223372036854775807 - 1, -1)"
            )?,
            None
        );
        assert_eq!(
            int_at(&db, "select add_business_days(0, 9223372036854775807)")?,
            None
        );
        assert_eq!(
            int_at(&db, "select add_business_days(0, -9223372036854775807 - 1)")?,
            None
        );
        assert_eq!(
            int_at(&db, "select business_days_between(0, 9223372036854775807)")?,
            None
        );
        // A negative (pre-1970) timestamp still works.
        assert_eq!(
            int_at(&db, "select add_business_days(-86400, 0)")?,
            Some(-86400)
        );
        Ok(())
    }

    #[test]
    fn quarter_and_leap_year_follow_the_calendar() -> rusqlite::Result<()> {
        let db = setup()?;
        let feb = "select quarter_of_year(cast(strftime('%s','2026-02-01') as integer))";
        let apr = "select quarter_of_year(cast(strftime('%s','2026-04-01') as integer))";
        let dec = "select quarter_of_year(cast(strftime('%s','2026-12-18') as integer))";
        let leap = "select is_leap_year_ts(cast(strftime('%s','2024-02-29') as integer))";
        let century = "select is_leap_year_ts(cast(strftime('%s','1900-02-28') as integer))";
        let y2000 = "select is_leap_year_ts(cast(strftime('%s','2000-02-29') as integer))";
        assert_eq!(int_at(&db, feb)?, Some(1));
        assert_eq!(int_at(&db, apr)?, Some(2));
        assert_eq!(int_at(&db, dec)?, Some(4));
        assert_eq!(int_at(&db, leap)?, Some(1));
        // 1900 is not a leap year, 2000 is.
        assert_eq!(int_at(&db, century)?, Some(0));
        assert_eq!(int_at(&db, y2000)?, Some(1));
        assert_eq!(
            int_at(&db, "select quarter_of_year(9223372036854775807)")?,
            None
        );
        assert_eq!(
            int_at(&db, "select is_leap_year_ts(9223372036854775807)")?,
            None
        );
        Ok(())
    }

    #[test]
    fn fiscal_year_starts_at_the_given_month() -> rusqlite::Result<()> {
        let db = setup()?;
        let mar31 = "select fiscal_year(cast(strftime('%s','2026-03-31') as integer), 4)";
        let apr01 = "select fiscal_year(cast(strftime('%s','2026-04-01') as integer), 4)";
        let dec18 = "select fiscal_year(cast(strftime('%s','2026-12-18') as integer), 4)";
        let jan05 = "select fiscal_year(cast(strftime('%s','2027-01-05') as integer), 4)";
        assert_eq!(int_at(&db, mar31)?, Some(2025));
        assert_eq!(int_at(&db, apr01)?, Some(2026));
        assert_eq!(int_at(&db, dec18)?, Some(2026));
        assert_eq!(int_at(&db, jan05)?, Some(2026));
        // A January start is the calendar year; invalid months yield NULL.
        assert_eq!(int_at(&db, "select fiscal_year(0, 1)")?, Some(1970));
        assert_eq!(int_at(&db, "select fiscal_year(0, 0)")?, None);
        assert_eq!(int_at(&db, "select fiscal_year(0, 13)")?, None);
        Ok(())
    }

    #[test]
    fn next_n_business_days_lists_consecutive_weekdays() -> rusqlite::Result<()> {
        let db = setup()?;
        let fri = "select next_n_business_days(cast(strftime('%s','2026-12-18') as integer), 3)";
        let sat = "select next_n_business_days(cast(strftime('%s','2026-12-19') as integer), 1)";
        let zero = "select next_n_business_days(cast(strftime('%s','2026-12-18') as integer), 0)";
        assert_eq!(
            text_at(&db, fri)?,
            Some("2026-12-21|2026-12-22|2026-12-23".to_string())
        );
        assert_eq!(text_at(&db, sat)?, Some("2026-12-21".to_string()));
        assert_eq!(text_at(&db, zero)?, Some(String::new()));
        // Negative and oversized counts yield NULL.
        assert_eq!(text_at(&db, "select next_n_business_days(0, -1)")?, None);
        assert_eq!(text_at(&db, "select next_n_business_days(0, 10001)")?, None);
        Ok(())
    }

    #[test]
    fn business_date_add_months_snaps_to_weekdays() -> rusqlite::Result<()> {
        let db = setup()?;
        // 2026-01-31 + 1 month = 2026-02-28 (Saturday) -> Monday 2026-03-02.
        let jan31 = "select datetime(business_date_add_months(cast(strftime('%s','2026-01-31 15:00:00') as integer), 1), 'unixepoch')";
        // 2026-12-21 - 1 month = 2026-11-21 (Saturday) -> Friday 2026-11-20.
        let dec21 = "select datetime(business_date_add_months(cast(strftime('%s','2026-12-21 09:00:00') as integer), -1), 'unixepoch')";
        // n = 0 is the identity, even on a weekend.
        let sat = "select business_date_add_months(cast(strftime('%s','2026-12-19 08:00:00') as integer), 0)";
        assert_eq!(
            text_at(&db, jan31)?,
            Some("2026-03-02 15:00:00".to_string())
        );
        assert_eq!(
            text_at(&db, dec21)?,
            Some("2026-11-20 09:00:00".to_string())
        );
        assert_eq!(
            int_at(&db, sat)?,
            int_at(
                &db,
                "select cast(strftime('%s','2026-12-19 08:00:00') as integer)"
            )?
        );
        Ok(())
    }

    #[test]
    fn negative_timestamps_before_epoch() -> rusqlite::Result<()> {
        let db = setup()?;
        // 1969-12-31 was a Wednesday, 1969-12-28 a Sunday.
        assert_eq!(int_at(&db, "select is_business_day(-86400)")?, Some(1));
        assert_eq!(int_at(&db, "select is_business_day(-345600)")?, Some(0));
        // Friday 1969-12-26 noon rolls to Monday 1969-12-29.
        let next = "select datetime(next_business_day(cast(strftime('%s','1969-12-26 12:00:00') as integer)), 'unixepoch')";
        assert_eq!(text_at(&db, next)?, Some("1969-12-29 00:00:00".to_string()));
        // A Saturday start moves to Friday going back and to Monday going on.
        let sat = "cast(strftime('%s','1969-12-27 08:00:00') as integer)";
        let back = format!("select datetime(add_business_days({sat}, -1), 'unixepoch')");
        let forward = format!("select datetime(add_business_days({sat}, 1), 'unixepoch')");
        assert_eq!(
            text_at(&db, &back)?,
            Some("1969-12-26 08:00:00".to_string())
        );
        assert_eq!(
            text_at(&db, &forward)?,
            Some("1969-12-29 08:00:00".to_string())
        );
        // Wednesday 1969-12-31 + 1 business day = Thursday 1970-01-01 (ts 0).
        assert_eq!(int_at(&db, "select add_business_days(-86400, 1)")?, Some(0));
        // Monday 1969-12-29 .. Friday 1970-01-02 = 5 weekdays.
        assert_eq!(
            int_at(&db, "select business_days_between(-259200, 86400)")?,
            Some(5)
        );
        assert_eq!(
            text_at(&db, "select iso_week(-86400)")?,
            Some("1970-W01".to_string())
        );
        assert_eq!(int_at(&db, "select quarter_of_year(-86400)")?, Some(4));
        assert_eq!(int_at(&db, "select fiscal_year(-86400, 4)")?, Some(1969));
        assert_eq!(
            int_at(
                &db,
                "select is_leap_year_ts(cast(strftime('%s','1968-02-29') as integer))"
            )?,
            Some(1)
        );
        Ok(())
    }

    #[test]
    fn weekend_starts_move_in_direction_of_travel() -> rusqlite::Result<()> {
        let db = setup()?;
        let sat = "cast(strftime('%s','2026-12-19 10:00:00') as integer)";
        let sun = "cast(strftime('%s','2026-12-20 10:00:00') as integer)";
        let sat_back = format!("select datetime(add_business_days({sat}, -1), 'unixepoch')");
        let sat_forward = format!("select datetime(add_business_days({sat}, 1), 'unixepoch')");
        let sun_back = format!("select datetime(add_business_days({sun}, -1), 'unixepoch')");
        let sun_forward = format!("select datetime(add_business_days({sun}, 1), 'unixepoch')");
        assert_eq!(
            text_at(&db, &sat_back)?,
            Some("2026-12-18 10:00:00".to_string())
        );
        assert_eq!(
            text_at(&db, &sat_forward)?,
            Some("2026-12-21 10:00:00".to_string())
        );
        assert_eq!(
            text_at(&db, &sun_back)?,
            Some("2026-12-18 10:00:00".to_string())
        );
        assert_eq!(
            text_at(&db, &sun_forward)?,
            Some("2026-12-21 10:00:00".to_string())
        );
        // n = 0 never moves, weekend or not.
        assert_eq!(
            int_at(&db, &format!("select add_business_days({sat}, 0) = {sat}"))?,
            Some(1)
        );
        // Whole weeks stay on the same weekday.
        assert_eq!(
            int_at(&db, "select add_business_days(cast(strftime('%s','2026-12-21') as integer), 5) = cast(strftime('%s','2026-12-28') as integer)")?,
            Some(1)
        );
        assert_eq!(
            int_at(&db, "select add_business_days(cast(strftime('%s','2026-12-21') as integer), -5) = cast(strftime('%s','2026-12-14') as integer)")?,
            Some(1)
        );
        Ok(())
    }

    #[test]
    fn extremes_and_huge_shifts_are_null() -> rusqlite::Result<()> {
        let db = setup()?;
        for sql in [
            "select add_business_days(0, 100000000)",
            "select add_business_days(0, -100000000)",
            "select add_business_days(-9223372036854775807 - 1, 0)",
            "select next_business_day(9223372036854775807)",
            "select next_business_day(-9223372036854775807 - 1)",
            "select quarter_of_year(-9223372036854775807 - 1)",
            "select fiscal_year(9223372036854775807, 1)",
            "select is_leap_year_ts(-9223372036854775807 - 1)",
            "select business_date_add_months(0, 9223372036854775807)",
            "select business_date_add_months(0, -9223372036854775807 - 1)",
            "select business_days_in_month(9223372036854775807)",
            "select next_n_business_days(9223372036854775807, 0)",
        ] {
            assert_eq!(int_at(&db, sql)?, None, "{sql}");
        }
        Ok(())
    }

    #[test]
    fn business_date_add_months_clamps_to_month_end() -> rusqlite::Result<()> {
        let db = setup()?;
        let cases = [
            // Leap February is a Thursday: no weekend snap.
            ("2024-01-31 12:00:00", 1, "2024-02-29 12:00:00"),
            ("2025-01-31 12:00:00", 1, "2025-02-28 12:00:00"),
            ("2024-03-31 12:00:00", -1, "2024-02-29 12:00:00"),
            // Feb 29 + 12 months clamps to Feb 28 (Friday).
            ("2024-02-29 12:00:00", 12, "2025-02-28 12:00:00"),
            ("2026-05-31 12:00:00", 1, "2026-06-30 12:00:00"),
            ("2026-08-31 12:00:00", 1, "2026-09-30 12:00:00"),
            ("2026-11-30 12:00:00", 1, "2026-12-30 12:00:00"),
        ];
        for (start, n, want) in cases {
            let sql = format!(
                "select datetime(business_date_add_months(cast(strftime('%s','{start}') as integer), {n}), 'unixepoch')"
            );
            assert_eq!(text_at(&db, &sql)?, Some(want.to_string()), "{start} {n}");
        }
        Ok(())
    }

    #[test]
    fn business_days_between_edge_cases() -> rusqlite::Result<()> {
        let db = setup()?;
        let day = |d: &str| format!("cast(strftime('%s','{d}') as integer)");
        // A single day counts 0 on weekends and 1 on weekdays.
        for (date, want) in [("2026-12-19", 0), ("2026-12-20", 0), ("2026-12-21", 1)] {
            let sql = format!("select business_days_between({}, {})", day(date), day(date));
            assert_eq!(int_at(&db, &sql)?, Some(want), "{date}");
        }
        // Monday..Sunday is one full week.
        assert_eq!(
            int_at(
                &db,
                &format!(
                    "select business_days_between({}, {})",
                    day("2026-12-14"),
                    day("2026-12-20")
                )
            )?,
            Some(5)
        );
        // The whole representable range.
        assert_eq!(
            int_at(
                &db,
                "select business_days_between(-8334601228800, 8210266876799)"
            )?,
            Some(136779663)
        );
        Ok(())
    }

    #[test]
    fn business_days_in_month_counts_weekdays() -> rusqlite::Result<()> {
        let db = setup()?;
        let month = |d: &str| {
            format!("select business_days_in_month(cast(strftime('%s','{d}') as integer))")
        };
        assert_eq!(int_at(&db, &month("2024-02-10"))?, Some(21)); // leap February
        assert_eq!(int_at(&db, &month("2026-02-10"))?, Some(20));
        assert_eq!(int_at(&db, &month("2024-01-10"))?, Some(23));
        assert_eq!(int_at(&db, &month("2026-12-19"))?, Some(23));
        // The last representable month still counts (December 262142).
        assert_eq!(
            int_at(&db, "select business_days_in_month(8210266876799)")?,
            Some(21)
        );
        Ok(())
    }

    #[test]
    fn easter_date_boundaries() -> rusqlite::Result<()> {
        let db = setup()?;
        // Earliest possible Easter (March 22) and latest (April 25).
        assert_eq!(
            text_at(&db, "select easter_date(1818)")?,
            Some("1818-03-22".to_string())
        );
        assert_eq!(
            text_at(&db, "select easter_date(2285)")?,
            Some("2285-03-22".to_string())
        );
        assert_eq!(
            text_at(&db, "select easter_date(1943)")?,
            Some("1943-04-25".to_string())
        );
        assert_eq!(
            text_at(&db, "select easter_date(2000)")?,
            Some("2000-04-23".to_string())
        );
        assert_eq!(
            text_at(&db, "select easter_date(1900)")?,
            Some("1900-04-15".to_string())
        );
        // Edges of the accepted year range.
        assert_eq!(
            text_at(&db, "select easter_date(1)")?,
            Some("0001-04-01".to_string())
        );
        assert_eq!(
            text_at(&db, "select easter_date(9999)")?,
            Some("9999-03-28".to_string())
        );
        assert_eq!(text_at(&db, "select easter_date(10000)")?, None);
        assert_eq!(text_at(&db, "select easter_date(-1)")?, None);
        Ok(())
    }

    #[test]
    fn next_n_business_days_range_edges() -> rusqlite::Result<()> {
        let db = setup()?;
        // The last representable day is a Monday: one more step is out of range.
        assert_eq!(
            text_at(&db, "select next_n_business_days(8210266876799, 1)")?,
            None
        );
        // From the Sunday before it, Monday is still representable.
        assert_eq!(
            text_at(&db, "select next_n_business_days(8210266876799 - 86400, 1)")?,
            Some("+262142-12-31".to_string())
        );
        // n = 0 needs no step but still validates the timestamp.
        assert_eq!(
            text_at(&db, "select next_n_business_days(8210266876799, 0)")?,
            Some(String::new())
        );
        assert_eq!(
            text_at(&db, "select next_n_business_days(-8334601228801, 0)")?,
            None
        );
        // First representable day is a Thursday.
        assert_eq!(
            text_at(&db, "select next_n_business_days(-8334601228800, 1)")?,
            Some("-262143-01-02".to_string())
        );
        // The list continues across the year boundary.
        assert_eq!(
            text_at(
                &db,
                "select next_n_business_days(cast(strftime('%s','2026-12-31') as integer), 2)"
            )?,
            Some("2027-01-01|2027-01-04".to_string())
        );
        Ok(())
    }
}

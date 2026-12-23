//! Time helpers for timestamps (unix seconds, UTC).
//!
//! The `ts` argument accepts INTEGER as well as REAL, numeric strings and ISO 8601 strings.
//! Timestamps outside chrono's representable range generally return `NULL`;
//! only `date_trunc` returns the input unchanged.

use crate::util::{err, flags, int};
use chrono::format::{Item, StrftimeItems};
use chrono::{DateTime, Datelike, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Utc};
use rusqlite::functions::{Context, FunctionFlags};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, Result};

pub fn register(db: &Connection) -> Result<()> {
    // now is non-deterministic, so do not set SQLITE_DETERMINISTIC.
    db.create_scalar_function("now_unix", 0, FunctionFlags::SQLITE_UTF8, |_ctx| {
        Ok(Utc::now().timestamp())
    })?;
    db.create_scalar_function("time_bucket", 2, flags(), |ctx| {
        Ok(bucket_floor(ts_arg(ctx, 1)?, int(ctx, 0)?))
    })?;
    db.create_scalar_function("time_bucket_ms", 2, flags(), |ctx| {
        Ok(bucket_floor(ts_arg(ctx, 1)?, int(ctx, 0)?))
    })?;
    db.create_scalar_function("date_trunc", 2, flags(), |ctx| {
        Ok(date_trunc(text_arg(ctx, 0)?, ts_arg(ctx, 1)?))
    })?;
    db.create_scalar_function("parse_time", 1, flags(), |ctx| {
        Ok(parse_time(text_arg(ctx, 0)?))
    })?;
    db.create_scalar_function("format_time", 2, flags(), |ctx| {
        Ok(format_time(ts_arg(ctx, 0)?, text_arg(ctx, 1)?))
    })?;
    db.create_scalar_function("day_of_week", 1, flags(), |ctx| {
        Ok(day_of_week(ts_arg(ctx, 0)?))
    })?;
    db.create_scalar_function("is_weekend", 1, flags(), |ctx| {
        Ok(is_weekend(ts_arg(ctx, 0)?))
    })?;
    db.create_scalar_function("to_seconds", 1, flags(), |ctx| {
        // Floor even for negative timestamps instead of truncating (-1500ms -> -2s).
        Ok(ts_arg(ctx, 0)?.div_euclid(1000))
    })?;
    db.create_scalar_function("to_millis", 1, flags(), |ctx| {
        Ok(ts_arg(ctx, 0)?.checked_mul(1000))
    })?;
    db.create_scalar_function("epoch_day", 1, flags(), |ctx| {
        Ok(epoch_day(ts_arg(ctx, 0)?))
    })?;
    db.create_scalar_function("duration_parse", 1, flags(), |ctx| {
        Ok(duration_parse(text_arg(ctx, 0)?))
    })?;
    db.create_scalar_function("duration_format", 1, flags(), |ctx| {
        Ok(duration_format(ts_arg(ctx, 0)?))
    })?;
    db.create_scalar_function("add_seconds", 2, flags(), |ctx| {
        Ok(add_seconds(ts_arg(ctx, 0)?, int(ctx, 1)?))
    })?;
    db.create_scalar_function("add_days", 2, flags(), |ctx| {
        Ok(add_days(ts_arg(ctx, 0)?, int(ctx, 1)?))
    })?;
    db.create_scalar_function("add_months", 2, flags(), |ctx| {
        Ok(add_months(ts_arg(ctx, 0)?, int(ctx, 1)?))
    })?;
    db.create_scalar_function("start_of_quarter", 1, flags(), |ctx| {
        Ok(start_of_quarter(ts_arg(ctx, 0)?))
    })?;
    db.create_scalar_function("days_in_month", 1, flags(), |ctx| {
        Ok(days_in_month(ts_arg(ctx, 0)?))
    })?;
    Ok(())
}

/// Converts unix seconds to a chrono datetime; `None` outside the representable range.
fn dt(ts: i64) -> Option<DateTime<Utc>> {
    DateTime::from_timestamp(ts, 0)
}

/// Borrows a TEXT argument without allocating.
fn text_arg<'a>(ctx: &'a Context<'_>, i: usize) -> Result<&'a str> {
    match ctx.get_raw(i) {
        ValueRef::Text(t) => std::str::from_utf8(t).map_err(|_| err("expected a text argument")),
        _ => Err(err("expected a text argument")),
    }
}

/// `ts` argument: accepts INTEGER, numeric/ISO 8601 TEXT and REAL.
///
/// Reads the type tag once and never re-converts the same argument.
fn ts_arg(ctx: &Context<'_>, i: usize) -> Result<i64> {
    match ctx.get_raw(i) {
        ValueRef::Integer(v) => Ok(v),
        ValueRef::Real(f) if f.is_finite() => Ok(f as i64),
        ValueRef::Text(t) => {
            if let Ok(t) = std::str::from_utf8(t) {
                let t = t.trim();
                if let Ok(v) = t.parse::<i64>() {
                    return Ok(v);
                }
                if let Some(v) = parse_time(t) {
                    return Ok(v);
                }
            }
            Err(err("expected an integer timestamp"))
        }
        _ => Err(err("expected an integer timestamp")),
    }
}

/// Floors `ts` to the start of a `size`-second bucket; `size <= 0` passes through.
fn bucket_floor(ts: i64, size: i64) -> i64 {
    if size <= 0 {
        return ts;
    }
    // Near i64::MIN the product is unrepresentable, so return the input then.
    ts.div_euclid(size).checked_mul(size).unwrap_or(ts)
}

/// Units recognized by `date_trunc`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Unit {
    Second,
    Minute,
    Hour,
    Day,
    Week,
    Month,
    Quarter,
    Year,
    Other,
}

/// Classifies a unit name (singular or plural, case-insensitive) in one normalization.
fn unit_of(part: &str) -> Unit {
    let p = part.trim();
    // Strip a one-character plural suffix ('s' or 'S') from the end.
    let p = match p.as_bytes().last() {
        Some(b's' | b'S') => &p[..p.len() - 1],
        _ => p,
    };
    match p.as_bytes().first().map(u8::to_ascii_lowercase) {
        Some(b's') if p.eq_ignore_ascii_case("second") => Unit::Second,
        Some(b'm') if p.eq_ignore_ascii_case("minute") => Unit::Minute,
        Some(b'm') if p.eq_ignore_ascii_case("month") => Unit::Month,
        Some(b'h') if p.eq_ignore_ascii_case("hour") => Unit::Hour,
        Some(b'd') if p.eq_ignore_ascii_case("day") => Unit::Day,
        Some(b'w') if p.eq_ignore_ascii_case("week") => Unit::Week,
        Some(b'q') if p.eq_ignore_ascii_case("quarter") => Unit::Quarter,
        Some(b'y') if p.eq_ignore_ascii_case("year") => Unit::Year,
        _ => Unit::Other,
    }
}

/// Truncates a timestamp to the start of the given unit (UTC, weeks start Monday).
///
/// Unknown units, or a `ts` outside the representable range for calendar units (week, month, quarter, year), are returned unchanged.
pub fn date_trunc(part: &str, ts: i64) -> i64 {
    let unit = unit_of(part);
    match unit {
        // Fixed-length units are computed without going through chrono.
        Unit::Second => ts,
        Unit::Minute => bucket_floor(ts, 60),
        Unit::Hour => bucket_floor(ts, 3_600),
        Unit::Day => bucket_floor(ts, 86_400),
        Unit::Week => {
            // Outside chrono's range, return the input unchanged as before.
            if dt(ts).is_none() {
                return ts;
            }
            // 1970-01-01 is a Thursday (3 when Monday-based). Find the week start with integer math only.
            let days = ts.div_euclid(86_400);
            let monday = (days + 3).rem_euclid(7);
            (days - monday).checked_mul(86_400).unwrap_or(ts)
        }
        Unit::Month | Unit::Quarter | Unit::Year => {
            let d = match dt(ts) {
                Some(d) => d,
                None => return ts,
            };
            let month = match unit {
                Unit::Month => d.month(),
                Unit::Quarter => ((d.month() - 1) / 3) * 3 + 1,
                _ => 1,
            };
            match NaiveDate::from_ymd_opt(d.year(), month, 1)
                .and_then(|date| date.and_hms_opt(0, 0, 0))
            {
                Some(naive) => naive.and_utc().timestamp(),
                None => ts,
            }
        }
        Unit::Other => ts,
    }
}

/// Converts RFC 3339 (with Z or an offset) or a plain datetime string to unix seconds.
///
/// Strings without a timezone are interpreted as UTC.
pub fn parse_time(s: &str) -> Option<i64> {
    let s = s.trim();
    // The zero-padded canonical form is parsed without chrono's format parsing.
    if let Some(v) = parse_canonical(s) {
        return Some(v);
    }
    if let Ok(d) = DateTime::parse_from_rfc3339(s) {
        return Some(d.timestamp());
    }
    const FORMATS: [&str; 6] = [
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%Y-%m-%d",
        "%Y/%m/%d %H:%M:%S",
        "%Y/%m/%d",
    ];
    for fmt in FORMATS {
        if let Ok(n) = NaiveDateTime::parse_from_str(s, fmt) {
            return Some(n.and_utc().timestamp());
        }
        if let Ok(d) = NaiveDate::parse_from_str(s, fmt) {
            return d.and_hms_opt(0, 0, 0).map(|n| n.and_utc().timestamp());
        }
    }
    None
}

/// Parses a fixed-width digit string into a number; `None` if anything else appears.
fn digits(b: &[u8]) -> Option<u32> {
    let mut v = 0u32;
    for &c in b {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v * 10 + u32::from(c - b'0');
    }
    Some(v)
}

/// Fast parser for canonical (zero-padded) dates and datetimes only.
///
/// Anything slightly off returns `None` and falls back to chrono's lenient parsing
/// (chrono accepts `2024-1-2` and even leap-second notation like `03:04:60`).
fn parse_canonical(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() != 10 && b.len() != 16 && b.len() != 19 {
        return None;
    }
    let sep = b[4];
    if (sep != b'-' && sep != b'/') || b[7] != sep {
        return None;
    }
    let year = digits(&b[0..4])? as i32;
    let month = digits(&b[5..7])?;
    let day = digits(&b[8..10])?;
    let date = NaiveDate::from_ymd_opt(year, month, day)?;
    if b.len() == 10 {
        return Some(date.and_hms_opt(0, 0, 0)?.and_utc().timestamp());
    }
    let time_sep = b[10];
    if time_sep != b' ' && time_sep != b'T' {
        return None;
    }
    let hour = digits(&b[11..13])?;
    let minute = digits(&b[14..16])?;
    let (hour, minute, second) = if b.len() == 16 {
        // Only `%Y-%m-%d %H:%M` accepts this shape.
        if sep != b'-' || time_sep != b' ' || b[13] != b':' {
            return None;
        }
        (hour, minute, 0)
    } else {
        // `%Y-%m-%dT%H:%M:%S` only allows a hyphen-separated date.
        if b[13] != b':' || b[16] != b':' || (time_sep == b'T' && sep != b'-') {
            return None;
        }
        (hour, minute, digits(&b[17..19])?)
    };
    let time = NaiveTime::from_hms_opt(hour, minute, second)?;
    Some(NaiveDateTime::new(date, time).and_utc().timestamp())
}

/// Formats common fixed patterns by hand; `None` for anything else.
///
/// `%Y` is 4 zero-padded digits only for years 0..=9999, so only that range is handled.
fn format_common(d: &DateTime<Utc>, fmt: &str) -> Option<String> {
    use std::fmt::Write as _;

    let year = d.year();
    let y4 = (0..=9999).contains(&year);
    let mut out = String::with_capacity(24);
    match fmt {
        "%Y-%m-%d" if y4 => {
            let _ = write!(out, "{:04}-{:02}-{:02}", year, d.month(), d.day());
        }
        "%Y-%m-%d %H:%M" if y4 => {
            let _ = write!(
                out,
                "{:04}-{:02}-{:02} {:02}:{:02}",
                year,
                d.month(),
                d.day(),
                d.hour(),
                d.minute()
            );
        }
        "%Y-%m-%d %H:%M:%S" if y4 => {
            let _ = write!(
                out,
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                year,
                d.month(),
                d.day(),
                d.hour(),
                d.minute(),
                d.second()
            );
        }
        "%Y-%m-%dT%H:%M:%S" if y4 => {
            let _ = write!(
                out,
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
                year,
                d.month(),
                d.day(),
                d.hour(),
                d.minute(),
                d.second()
            );
        }
        "%H:%M" => {
            let _ = write!(out, "{:02}:{:02}", d.hour(), d.minute());
        }
        "%H:%M:%S" => {
            let _ = write!(out, "{:02}:{:02}:{:02}", d.hour(), d.minute(), d.second());
        }
        _ => return None,
    }
    Some(out)
}

/// Formats unix seconds with a strftime pattern; `NULL` for a bad pattern or out-of-range value.
pub fn format_time(ts: i64, fmt: &str) -> Option<String> {
    use std::fmt::Write as _;

    let d = dt(ts)?;
    if let Some(out) = format_common(&d, fmt) {
        return Some(out);
    }
    // chrono's Display returns Err for invalid specifiers and to_string() panics.
    if StrftimeItems::new(fmt).any(|item| matches!(item, Item::Error)) {
        return None;
    }
    let mut out = String::new();
    match write!(out, "{}", d.format(fmt)) {
        Ok(()) => Some(out),
        Err(_) => None,
    }
}

/// Returns the weekday as 1 (Monday) through 7 (Sunday); `NULL` when out of range.
pub fn day_of_week(ts: i64) -> Option<i64> {
    dt(ts).map(|d| d.weekday().number_from_monday() as i64)
}

/// True on Saturday or Sunday; `NULL` when out of range.
pub fn is_weekend(ts: i64) -> Option<bool> {
    dt(ts).map(|d| d.weekday().num_days_from_monday() >= 5)
}

/// Seconds for a unit suffix (case-insensitive); looks at a single ASCII byte.
fn duration_unit(b: u8) -> Option<i128> {
    match b.to_ascii_lowercase() {
        b's' => Some(1),
        b'm' => Some(60),
        b'h' => Some(3_600),
        b'd' => Some(86_400),
        b'w' => Some(604_800),
        _ => None,
    }
}

/// Converts a duration string to seconds (e.g. `"1h30m"` -> 5400, `"90"` -> 90).
///
/// A leading sign applies to the whole value, and fractions (`"1.5h"`) are supported.
/// A trailing number without a unit counts as seconds, and an unknown unit discards the number just before it.
pub fn duration_parse(s: &str) -> i64 {
    let s = s.trim();
    let (neg, body) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    let bytes = body.as_bytes();

    let mut total: i128 = 0;
    let mut int_part: i128 = 0;
    let mut frac_part: i128 = 0;
    let mut frac_scale: i128 = 1;
    let mut has_digits = false;
    let mut in_fraction = false;

    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_digit() {
            has_digits = true;
            let d = i128::from(b - b'0');
            if in_fraction {
                // Accumulate the fractional part while it cannot overflow.
                if frac_scale < 1_000_000_000_000_000_000 {
                    frac_part = frac_part * 10 + d;
                    frac_scale *= 10;
                }
            } else {
                int_part = int_part.saturating_mul(10).saturating_add(d);
            }
        } else if b == b'.' && has_digits && !in_fraction {
            in_fraction = true;
        } else if let Some(mult) = duration_unit(b) {
            if has_digits {
                let segment = int_part
                    .saturating_mul(mult)
                    .saturating_add(frac_part.saturating_mul(mult) / frac_scale);
                total = total.saturating_add(segment);
            }
            int_part = 0;
            frac_part = 0;
            frac_scale = 1;
            has_digits = false;
            in_fraction = false;
        } else if b.is_ascii_whitespace() || b == 0x0B {
            // Whitespace between number and unit is ignored (\x0B behaves like char::is_whitespace).
        } else if b < 0x80 {
            // Unknown unit: the number just read is discarded.
            int_part = 0;
            frac_part = 0;
            frac_scale = 1;
            has_digits = false;
            in_fraction = false;
        } else {
            // Decode one non-ASCII character at a time, preserving Unicode whitespace.
            let c = match body[i..].chars().next() {
                Some(c) => c,
                None => break,
            };
            if !c.is_whitespace() {
                int_part = 0;
                frac_part = 0;
                frac_scale = 1;
                has_digits = false;
                in_fraction = false;
            }
            i += c.len_utf8();
            continue;
        }
        i += 1;
    }
    if has_digits {
        total = total.saturating_add(int_part.saturating_add(frac_part / frac_scale));
    }
    if neg {
        total = total.saturating_neg();
    }
    total.clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

/// Formats seconds as a duration (e.g. 5400 -> `"1h30m"`); negatives get a leading `-`.
pub fn duration_format(secs: i64) -> String {
    use std::fmt::Write as _;

    let (neg, mut rem) = if secs < 0 {
        (true, secs.unsigned_abs())
    } else {
        (false, secs as u64)
    };
    let mut out = String::with_capacity(24);
    for (unit, name) in [
        (604_800u64, 'w'),
        (86_400, 'd'),
        (3_600, 'h'),
        (60, 'm'),
        (1, 's'),
    ] {
        if rem >= unit {
            // Append without an intermediate String (writing to a String cannot fail).
            let _ = write!(out, "{}{}", rem / unit, name);
            rem %= unit;
        }
    }
    if out.is_empty() {
        out.push_str("0s");
    }
    if neg {
        out.insert(0, '-');
    }
    out
}

/// Adds `n` seconds to `ts`; overflow gives `NULL`.
pub fn add_seconds(ts: i64, n: i64) -> Option<i64> {
    ts.checked_add(n)
}

/// Adds `n` days to `ts`; overflow gives `NULL`.
pub fn add_days(ts: i64, n: i64) -> Option<i64> {
    ts.checked_add(n.checked_mul(86_400)?)
}

/// Adds `n` months to `ts`, clamping the day to the target month's end (time is kept).
pub fn add_months(ts: i64, n: i64) -> Option<i64> {
    let naive = dt(ts)?.naive_utc();
    let date = naive.date();
    let month_index = (date.year() as i64)
        .checked_mul(12)?
        .checked_add(date.month0() as i64)?
        .checked_add(n)?;
    let year = i32::try_from(month_index.div_euclid(12)).ok()?;
    let month = month_index.rem_euclid(12) as u32 + 1;
    let day = date.day().min(days_in_month_ym(year, month)?);
    let out = NaiveDateTime::new(NaiveDate::from_ymd_opt(year, month, day)?, naive.time());
    Some(out.and_utc().timestamp())
}

/// Start of the quarter containing `ts` (00:00 UTC); `NULL` when out of range.
pub fn start_of_quarter(ts: i64) -> Option<i64> {
    let d = dt(ts)?;
    let month = ((d.month() - 1) / 3) * 3 + 1;
    let naive = NaiveDate::from_ymd_opt(d.year(), month, 1)?.and_hms_opt(0, 0, 0)?;
    Some(naive.and_utc().timestamp())
}

/// Number of days in the month containing `ts`; `NULL` when out of range.
pub fn days_in_month(ts: i64) -> Option<i64> {
    let d = dt(ts)?;
    days_in_month_ym(d.year(), d.month()).map(i64::from)
}

/// Day count since 1970-01-01; negative timestamps floor toward the past.
pub fn epoch_day(ts: i64) -> i64 {
    ts.div_euclid(86_400)
}

/// Gregorian leap-year test (works for negative years too).
fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

/// Days in a year/month; `None` for an invalid month.
fn days_in_month_ym(year: i32, month: u32) -> Option<u32> {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => Some(31),
        4 | 6 | 9 | 11 => Some(30),
        2 => Some(if is_leap_year(year) { 29 } else { 28 }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    fn int_at(db: &Connection, sql: &str) -> Result<Option<i64>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn text_at(db: &Connection, sql: &str) -> Result<Option<String>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    #[test]
    fn date_trunc_handles_boundaries_and_negative_timestamps() -> Result<()> {
        let db = setup()?;
        let sql = |unit: &str| {
            format!(
                "select datetime(date_trunc('{unit}', cast(strftime('%s','2024-01-04 01:01:01') as integer)), 'unixepoch')"
            )
        };
        assert_eq!(
            text_at(&db, &sql("minute"))?,
            Some("2024-01-04 01:01:00".into())
        );
        assert_eq!(
            text_at(&db, &sql("hour"))?,
            Some("2024-01-04 01:00:00".into())
        );
        assert_eq!(
            text_at(&db, &sql("day"))?,
            Some("2024-01-04 00:00:00".into())
        );
        // Weeks start on Monday.
        assert_eq!(
            text_at(&db, &sql("week"))?,
            Some("2024-01-01 00:00:00".into())
        );
        assert_eq!(
            text_at(&db, &sql("month"))?,
            Some("2024-01-01 00:00:00".into())
        );
        assert_eq!(
            text_at(&db, &sql("quarter"))?,
            Some("2024-01-01 00:00:00".into())
        );
        assert_eq!(
            text_at(&db, &sql("year"))?,
            Some("2024-01-01 00:00:00".into())
        );
        // Second quarter.
        assert_eq!(
            text_at(&db, "select datetime(date_trunc('quarter', cast(strftime('%s','2024-05-17 10:00:00') as integer)), 'unixepoch')")?,
            Some("2024-04-01 00:00:00".into())
        );
        // Before 1970 (negative timestamp).
        assert_eq!(
            text_at(&db, "select datetime(date_trunc('month', -1), 'unixepoch')")?,
            Some("1969-12-01 00:00:00".into())
        );
        assert_eq!(
            text_at(&db, "select datetime(date_trunc('week', -1), 'unixepoch')")?,
            Some("1969-12-29 00:00:00".into())
        );
        // Out-of-range calendar units and unknown units return the input unchanged.
        assert_eq!(
            int_at(&db, "select date_trunc('month', 9223372036854775807)")?,
            Some(i64::MAX)
        );
        assert_eq!(int_at(&db, "select date_trunc('bogus', 123)")?, Some(123));
        Ok(())
    }

    #[test]
    fn parse_time_handles_timezones_and_format_time_rejects_bad_formats() -> Result<()> {
        let db = setup()?;
        // Z, an offset, and no timezone (treated as UTC) all mean the same instant.
        assert_eq!(
            int_at(&db, "select parse_time('2024-01-02T03:04:05Z') = parse_time('2024-01-02T12:04:05+09:00')")?,
            Some(1)
        );
        assert_eq!(
            int_at(
                &db,
                "select parse_time('2024-01-02T03:04:05Z') = parse_time('2024-01-02 03:04:05')"
            )?,
            Some(1)
        );
        // A date alone is 00:00 UTC, so it does not match the time above.
        assert_eq!(
            int_at(
                &db,
                "select parse_time('2024-01-02T03:04:05Z') = parse_time('2024-01-02')"
            )?,
            Some(0)
        );
        assert_eq!(int_at(&db, "select parse_time('nope')")?, None);
        assert_eq!(
            text_at(&db, "select format_time(0, '%Y-%m-%d %H:%M:%S')")?,
            Some("1970-01-01 00:00:00".into())
        );
        // A bad pattern gives NULL instead of panicking.
        assert_eq!(text_at(&db, "select format_time(0, '%Q')")?, None);
        assert_eq!(
            text_at(&db, "select format_time(9223372036854775807, '%Y')")?,
            None
        );
        Ok(())
    }

    #[test]
    fn duration_parse_and_format_cover_units_signs_and_fractions() -> Result<()> {
        let db = setup()?;
        assert_eq!(int_at(&db, "select duration_parse('1h30m')")?, Some(5400));
        assert_eq!(int_at(&db, "select duration_parse('90')")?, Some(90));
        assert_eq!(int_at(&db, "select duration_parse('1d')")?, Some(86_400));
        assert_eq!(int_at(&db, "select duration_parse('1D 2h')")?, Some(93_600));
        assert_eq!(int_at(&db, "select duration_parse('-1h')")?, Some(-3_600));
        assert_eq!(int_at(&db, "select duration_parse('1.5h')")?, Some(5_400));
        assert_eq!(int_at(&db, "select duration_parse('1x')")?, Some(0));
        assert_eq!(int_at(&db, "select duration_parse('nonsense')")?, Some(0));
        assert_eq!(
            int_at(&db, "select duration_parse('9999999999999999999999w')")?,
            Some(i64::MAX)
        );
        assert_eq!(
            text_at(&db, "select duration_format(5400)")?,
            Some("1h30m".into())
        );
        assert_eq!(
            text_at(&db, "select duration_format(0)")?,
            Some("0s".into())
        );
        assert_eq!(
            text_at(&db, "select duration_format(-90)")?,
            Some("-1m30s".into())
        );
        Ok(())
    }

    #[test]
    fn time_bucket_floors_negatives_and_clamps_overflow() -> Result<()> {
        let db = setup()?;
        assert_eq!(int_at(&db, "select time_bucket(10, 9)")?, Some(0));
        assert_eq!(int_at(&db, "select time_bucket(10, -1)")?, Some(-10));
        assert_eq!(int_at(&db, "select time_bucket(10, -10)")?, Some(-10));
        assert_eq!(int_at(&db, "select time_bucket(0, 123)")?, Some(123));
        // i64::MIN has no representable floor bucket, so the input is returned.
        assert_eq!(
            int_at(&db, "select time_bucket(10, -9223372036854775807 - 1)")?,
            Some(i64::MIN)
        );
        assert_eq!(int_at(&db, "select time_bucket_ms(1000, -1)")?, Some(-1000));
        assert_eq!(int_at(&db, "select to_seconds(-1500)")?, Some(-2));
        assert_eq!(int_at(&db, "select to_millis(-1)")?, Some(-1000));
        assert_eq!(int_at(&db, "select to_millis(9223372036854775807)")?, None);
        Ok(())
    }

    #[test]
    fn day_of_week_is_one_to_seven_and_weekend_is_saturday_sunday() -> Result<()> {
        let db = setup()?;
        // 2026-12-18 is a Friday, 2026-12-20 a Sunday and 2026-12-19 a Saturday.
        assert_eq!(
            int_at(
                &db,
                "select day_of_week(cast(strftime('%s','2026-12-18') as integer))"
            )?,
            Some(5)
        );
        assert_eq!(
            int_at(
                &db,
                "select day_of_week(cast(strftime('%s','2026-12-20') as integer))"
            )?,
            Some(7)
        );
        assert_eq!(
            int_at(&db, "select day_of_week(9223372036854775807)")?,
            None
        );
        assert_eq!(
            int_at(
                &db,
                "select is_weekend(cast(strftime('%s','2026-12-19') as integer))"
            )?,
            Some(1)
        );
        assert_eq!(
            int_at(
                &db,
                "select is_weekend(cast(strftime('%s','2026-12-18') as integer))"
            )?,
            Some(0)
        );
        Ok(())
    }

    #[test]
    fn add_helpers_clamp_month_end_and_detect_overflow() -> Result<()> {
        let db = setup()?;
        let jan31 = "cast(strftime('%s','2024-01-31 12:00:00') as integer)";
        assert_eq!(
            text_at(
                &db,
                &format!("select datetime(add_months({jan31}, 1), 'unixepoch')")
            )?,
            Some("2024-02-29 12:00:00".into())
        );
        // 13 months later is 2025-02, so day 31 clamps to 28.
        assert_eq!(
            text_at(
                &db,
                &format!("select datetime(add_months({jan31}, 13), 'unixepoch')")
            )?,
            Some("2025-02-28 12:00:00".into())
        );
        assert_eq!(
            text_at(
                &db,
                "select datetime(add_months(cast(strftime('%s','2024-03-31') as integer), -1), 'unixepoch')"
            )?,
            Some("2024-02-29 00:00:00".into())
        );
        assert_eq!(int_at(&db, "select add_seconds(0, 90)")?, Some(90));
        assert_eq!(int_at(&db, "select add_days(0, -1)")?, Some(-86_400));
        assert_eq!(
            int_at(&db, "select add_days(9223372036854775807, 1)")?,
            None
        );
        assert_eq!(
            int_at(&db, "select add_months(0, 9223372036854775807)")?,
            None
        );
        Ok(())
    }

    #[test]
    fn quarter_and_days_in_month_helpers() -> Result<()> {
        let db = setup()?;
        assert_eq!(
            text_at(
                &db,
                "select datetime(start_of_quarter(cast(strftime('%s','2024-05-17 10:00:00') as integer)), 'unixepoch')"
            )?,
            Some("2024-04-01 00:00:00".into())
        );
        assert_eq!(
            text_at(
                &db,
                "select datetime(start_of_quarter(cast(strftime('%s','2024-01-01 00:00:00') as integer)), 'unixepoch')"
            )?,
            Some("2024-01-01 00:00:00".into())
        );
        assert_eq!(
            int_at(
                &db,
                "select days_in_month(cast(strftime('%s','2024-02-10') as integer))"
            )?,
            Some(29)
        );
        assert_eq!(
            int_at(
                &db,
                "select days_in_month(cast(strftime('%s','2023-02-10') as integer))"
            )?,
            Some(28)
        );
        assert_eq!(
            int_at(
                &db,
                "select days_in_month(cast(strftime('%s','2026-12-01') as integer))"
            )?,
            Some(31)
        );
        assert_eq!(
            int_at(&db, "select start_of_quarter(9223372036854775807)")?,
            None
        );
        Ok(())
    }

    #[test]
    fn epoch_day_floors_negative_timestamps() -> Result<()> {
        let db = setup()?;
        assert_eq!(int_at(&db, "select epoch_day(0)")?, Some(0));
        assert_eq!(int_at(&db, "select epoch_day(86399)")?, Some(0));
        assert_eq!(int_at(&db, "select epoch_day(86400)")?, Some(1));
        assert_eq!(int_at(&db, "select epoch_day(-1)")?, Some(-1));
        assert_eq!(int_at(&db, "select epoch_day(-86400)")?, Some(-1));
        assert_eq!(int_at(&db, "select epoch_day(-86401)")?, Some(-2));
        assert_eq!(
            int_at(&db, "select epoch_day(-9223372036854775807 - 1)")?,
            Some(-106751991167301)
        );
        assert_eq!(
            int_at(&db, "select epoch_day(9223372036854775807)")?,
            Some(106751991167300)
        );
        Ok(())
    }

    #[test]
    fn negative_timestamps_truncate_toward_the_past() -> Result<()> {
        let db = setup()?;
        // Even negative ts floors toward the past rather than truncating (before 1970).
        assert_eq!(int_at(&db, "select date_trunc('day', -1)")?, Some(-86_400));
        assert_eq!(int_at(&db, "select date_trunc('hour', -1)")?, Some(-3_600));
        assert_eq!(int_at(&db, "select date_trunc('minute', -61)")?, Some(-120));
        assert_eq!(
            text_at(
                &db,
                "select datetime(date_trunc('quarter', -1), 'unixepoch')"
            )?,
            Some("1969-10-01 00:00:00".into())
        );
        assert_eq!(
            text_at(&db, "select datetime(date_trunc('year', -1), 'unixepoch')")?,
            Some("1969-01-01 00:00:00".into())
        );
        Ok(())
    }

    #[test]
    fn parse_time_fast_path_matches_lenient_chrono_parsing() -> Result<()> {
        let db = setup()?;
        // Canonical forms take the fast path; malformed ones (single-digit month/day) match via chrono fallback.
        assert_eq!(
            int_at(
                &db,
                "select parse_time('2024-1-2') = parse_time('2024-01-02')"
            )?,
            Some(1)
        );
        assert_eq!(
            int_at(
                &db,
                "select parse_time('2024/1/2') = parse_time('2024-01-02')"
            )?,
            Some(1)
        );
        assert_eq!(
            int_at(
                &db,
                "select parse_time('2024-01-02T03:04:05') = parse_time('2024-01-02 03:04:05')"
            )?,
            Some(1)
        );
        // Leap-second notation (60s) still maps to the preceding second.
        assert_eq!(
            int_at(
                &db,
                "select parse_time('2024-01-02 03:04:60') = parse_time('2024-01-02 03:04:59')"
            )?,
            Some(1)
        );
        // Invalid dates, times and the empty string give NULL.
        assert_eq!(
            int_at(&db, "select parse_time('2024-01-02 25:00:00')")?,
            None
        );
        assert_eq!(int_at(&db, "select parse_time('2024-02-30')")?, None);
        assert_eq!(int_at(&db, "select parse_time('')")?, None);
        assert_eq!(int_at(&db, "select parse_time('   ')")?, None);
        Ok(())
    }

    #[test]
    fn format_time_common_fast_paths_and_empty_format() -> Result<()> {
        let db = setup()?;
        let ts = 1_704_164_645; // 2024-01-02 03:04:05 UTC
        assert_eq!(
            text_at(
                &db,
                &format!("select format_time({ts}, '%Y-%m-%d %H:%M:%S')")
            )?,
            Some("2024-01-02 03:04:05".into())
        );
        assert_eq!(
            text_at(
                &db,
                &format!("select format_time({ts}, '%Y-%m-%dT%H:%M:%S')")
            )?,
            Some("2024-01-02T03:04:05".into())
        );
        assert_eq!(
            text_at(&db, &format!("select format_time({ts}, '%Y-%m-%d %H:%M')"))?,
            Some("2024-01-02 03:04".into())
        );
        assert_eq!(
            text_at(&db, &format!("select format_time({ts}, '%Y-%m-%d')"))?,
            Some("2024-01-02".into())
        );
        assert_eq!(
            text_at(&db, &format!("select format_time({ts}, '%H:%M:%S')"))?,
            Some("03:04:05".into())
        );
        // An empty pattern gives an empty string; a dangling '%' or unknown specifier gives NULL.
        assert_eq!(
            text_at(&db, "select format_time(0, '')")?,
            Some(String::new())
        );
        assert_eq!(text_at(&db, "select format_time(0, '%')")?, None);
        assert_eq!(text_at(&db, "select format_time(0, '%Q')")?, None);
        Ok(())
    }

    #[test]
    fn date_trunc_accepts_text_and_real_timestamps() -> Result<()> {
        let db = setup()?;
        assert_eq!(
            int_at(&db, "select date_trunc('hour', '7200')")?,
            Some(7_200)
        );
        assert_eq!(
            int_at(&db, "select date_trunc('day', '2024-01-02T03:04:05Z')")?,
            Some(1_704_153_600)
        );
        // REAL is truncated to an integer before flooring (3599.9 -> 3599 -> 0).
        assert_eq!(int_at(&db, "select date_trunc('hour', 3599.9)")?, Some(0));
        // Unparseable TEXT is an error (not NULL).
        assert!(int_at(&db, "select date_trunc('day', 'nope')").is_err());
        Ok(())
    }

    #[test]
    fn extreme_timestamps_stay_within_documented_behavior() -> Result<()> {
        let db = setup()?;
        let min = "-9223372036854775807 - 1";
        let max = "9223372036854775807";
        // Fixed-length units pass through when the product overflows; calendar units when out of range.
        assert_eq!(
            int_at(&db, &format!("select date_trunc('minute', {min})"))?,
            Some(i64::MIN)
        );
        assert_eq!(
            int_at(&db, &format!("select date_trunc('week', {min})"))?,
            Some(i64::MIN)
        );
        assert_eq!(
            int_at(&db, &format!("select date_trunc('month', {min})"))?,
            Some(i64::MIN)
        );
        assert_eq!(
            int_at(&db, &format!("select date_trunc('second', {max})"))?,
            Some(i64::MAX)
        );
        assert_eq!(
            int_at(&db, &format!("select date_trunc('year', {max})"))?,
            Some(i64::MAX)
        );
        // Calendar helpers return NULL outside the representable range.
        assert_eq!(int_at(&db, &format!("select days_in_month({max})"))?, None);
        assert_eq!(
            int_at(&db, &format!("select start_of_quarter({min})"))?,
            None
        );
        assert_eq!(int_at(&db, &format!("select day_of_week({min})"))?, None);
        assert_eq!(int_at(&db, &format!("select add_months({max}, 1)"))?, None);
        Ok(())
    }

    #[test]
    fn leap_years_and_month_ends() -> Result<()> {
        let db = setup()?;
        assert_eq!(
            int_at(&db, "select days_in_month(parse_time('2000-02-10'))")?,
            Some(29)
        );
        assert_eq!(
            int_at(&db, "select days_in_month(parse_time('1900-02-10'))")?,
            Some(28)
        );
        assert_eq!(
            int_at(&db, "select days_in_month(parse_time('2024-02-10'))")?,
            Some(29)
        );
        assert_eq!(
            int_at(&db, "select days_in_month(parse_time('2023-02-10'))")?,
            Some(28)
        );
        // Month-end clamps to the target month's end.
        assert_eq!(
            text_at(
                &db,
                "select datetime(add_months(parse_time('2023-01-31'), 1), 'unixepoch')"
            )?,
            Some("2023-02-28 00:00:00".into())
        );
        assert_eq!(
            text_at(
                &db,
                "select datetime(add_months(parse_time('2024-02-29'), -12), 'unixepoch')"
            )?,
            Some("2023-02-28 00:00:00".into())
        );
        Ok(())
    }

    #[test]
    fn timestamps_are_utc_without_dst() -> Result<()> {
        let db = setup()?;
        // These are UTC even on US DST switch days, so nonexistent or ambiguous times round-trip unchanged.
        for s in ["2024-03-10 02:30:00", "2024-11-03 01:30:00"] {
            assert_eq!(
                text_at(
                    &db,
                    &format!("select format_time(parse_time('{s}'), '%Y-%m-%d %H:%M:%S')")
                )?,
                Some(s.to_string())
            );
        }
        Ok(())
    }

    #[test]
    fn duration_parse_scans_bytes_and_keeps_unicode_whitespace() -> Result<()> {
        let db = setup()?;
        assert_eq!(int_at(&db, "select duration_parse('')")?, Some(0));
        assert_eq!(int_at(&db, "select duration_parse('+1h')")?, Some(3_600));
        assert_eq!(int_at(&db, "select duration_parse('-0')")?, Some(0));
        // Full-width space and NBSP are ignored as whitespace too.
        assert_eq!(
            int_at(&db, "select duration_parse('1\u{3000}h')")?,
            Some(3_600)
        );
        assert_eq!(
            int_at(&db, "select duration_parse('1\u{00a0}h')")?,
            Some(3_600)
        );
        // An unknown character discards the preceding number.
        assert_eq!(int_at(&db, "select duration_parse('1é2h')")?, Some(7_200));
        assert_eq!(int_at(&db, "select duration_parse('1h-30m')")?, Some(5_400));
        // A fraction without a unit truncates anything below a second.
        assert_eq!(int_at(&db, "select duration_parse('1.5')")?, Some(1));
        assert_eq!(
            text_at(&db, "select duration_format(694861)")?,
            Some("1w1d1h1m1s".into())
        );
        assert_eq!(
            text_at(&db, "select duration_format(-9223372036854775807 - 1)")?,
            Some("-15250284452471w3d15h30m8s".into())
        );
        Ok(())
    }
}

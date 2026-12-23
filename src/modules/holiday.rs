//! Holiday calendars for Japan, the United States and China.
//!
//! Timestamps are unix seconds (`i64`, UTC) and years are integers in
//! `1..=9999` (the same bounds as `easter_date` in `date_business`); anything
//! outside that range yields `NULL`. Dates are `YYYY-MM-DD` and every list is
//! `date:name` entries joined by `|`, sorted by date.
//!
//! Functions:
//! - `holiday_jp(year)` -> Japanese national holidays
//! - `holiday_us(year)` -> United States federal-style holidays
//! - `holiday_cn(year)` -> major Chinese festivals
//! - `is_holiday(ts, country)` -> 1 when the UTC date of `ts` is a holiday of
//!   `country`, 0 otherwise
//! - `holidays_between(start_ts, end_ts, country)` -> the holidays in the
//!   inclusive date range `[start_ts, end_ts]`; the empty string when there
//!   are none, `NULL` when the range is reversed
//! - `next_holiday(ts, country)` -> the first holiday strictly after the day
//!   of `ts` as `date:name`
//! - `holiday_count(year, country)` -> number of holidays in the year
//!
//! `country` is `jp`, `us` or `cn` (case-insensitive); other values yield
//! `NULL`.
//!
//! Notes:
//! - Japan: fixed dates, Happy Monday holidays and the two equinoxes from
//!   the standard approximation formula. Substitute holidays and
//!   citizens' holidays are NOT included. The current (Reiwa)
//!   holiday law is applied to every year; historical rule changes are not
//!   modeled.
//! - United States: the fixed-date and weekday-based federal holidays; the
//!   observed-date shifts (a Saturday holiday moved to Friday etc.) are not
//!   applied.
//! - China: New Year, the Spring Festival, Qingming, Dragon Boat, Mid-Autumn
//!   and National Day. The three lunar festivals come from a small table and
//!   are omitted outside its range because the Chinese lunar calendar cannot
//!   be derived from the Gregorian one. The surrounding golden-week blocks
//!   and make-up workdays are not expanded.
//! - No Easter-based date is needed here (none of the three lists uses
//!   Easter), so `easter_date` is not duplicated.
//!
//! Implementation: dates are proleptic Gregorian unix day numbers (`i64`)
//! rather than `NaiveDate`s, and each year's sorted list is memoised per
//! thread behind an `Arc` so repeated calls only pay for formatting.

use crate::util::{flags, int, s};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("holiday_jp", 1, flags(), |ctx| Ok(holiday_jp(int(ctx, 0)?)))?;
    db.create_scalar_function("holiday_us", 1, flags(), |ctx| Ok(holiday_us(int(ctx, 0)?)))?;
    db.create_scalar_function("holiday_cn", 1, flags(), |ctx| Ok(holiday_cn(int(ctx, 0)?)))?;
    db.create_scalar_function("is_holiday", 2, flags(), |ctx| {
        Ok(is_holiday(int(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("holidays_between", 3, flags(), |ctx| {
        Ok(holidays_between(int(ctx, 0)?, int(ctx, 1)?, &s(ctx, 2)?))
    })?;
    db.create_scalar_function("next_holiday", 2, flags(), |ctx| {
        Ok(next_holiday(int(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("holiday_count", 2, flags(), |ctx| {
        Ok(holiday_count(int(ctx, 0)?, &s(ctx, 1)?))
    })?;
    Ok(())
}

/// Supported year bounds.
const MIN_YEAR: i64 = 1;
const MAX_YEAR: i64 = 9999;

/// Seconds per day; every timestamp is split into days + time of day.
const SECONDS_PER_DAY: i64 = 86_400;

/// Day number of 0001-01-01, the first day of the supported year range.
const MIN_DAY: i64 = -719_162;
/// Day number of 9999-12-31, the last day of the supported year range.
const MAX_DAY: i64 = 2_932_896;

fn year_in_range(year: i64) -> bool {
    (MIN_YEAR..=MAX_YEAR).contains(&year)
}

#[derive(Clone, Copy)]
enum Country {
    Jp,
    Us,
    Cn,
}

impl Country {
    /// Slot of the country in the per-thread cache.
    #[inline]
    fn index(self) -> usize {
        match self {
            Country::Jp => 0,
            Country::Us => 1,
            Country::Cn => 2,
        }
    }
}

/// Parse a country code (`jp`, `us`, `cn`, case-insensitive).
fn parse_country(name: &str) -> Option<Country> {
    let name = name.trim();
    if name.eq_ignore_ascii_case("jp") {
        Some(Country::Jp)
    } else if name.eq_ignore_ascii_case("us") {
        Some(Country::Us)
    } else if name.eq_ignore_ascii_case("cn") {
        Some(Country::Cn)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Proleptic Gregorian day numbers
// ---------------------------------------------------------------------------

#[inline]
fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

/// Length of a month, `0` for an invalid month.
fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Gregorian (year, month, day) of a unix day number.
///
/// Howard Hinnant's `civil_from_days`, the same algorithm as `date_business`.
/// Callers pass day numbers within `MIN_DAY..=MAX_DAY`, so the `i32` cast
/// cannot truncate.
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
/// Callers keep `year` inside 1-9999, so the `i32` intermediates fit.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = (year - (month <= 2) as i64) as i32;
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u32; // [0, 399]
    let mp = (if month > 2 { month - 3 } else { month + 9 }) as u32; // [0, 11]
    let doy = (153 * mp + 2) / 5 + day as u32 - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era as i64 * 146_097 + doe as i64 - 719_468
}

/// Monday-based weekday of a unix day number (0 = Monday).
/// 1970-01-01 (day 0) was a Thursday.
#[inline]
fn weekday_from_days(days: i64) -> i64 {
    (days + 3).rem_euclid(7)
}

/// Day number of a timestamp, or `None` outside years 1-9999.
///
/// Every holiday function is `NULL` outside that range, so the cheap day
/// range test replaces materialising a calendar date.
#[inline]
fn to_days(ts: i64) -> Option<i64> {
    let days = ts.div_euclid(SECONDS_PER_DAY);
    if (MIN_DAY..=MAX_DAY).contains(&days) {
        Some(days)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Holiday computation
// ---------------------------------------------------------------------------

/// Push a date when it is valid (a real month/day in the proleptic
/// Gregorian calendar).
fn push_date(
    out: &mut Vec<(i64, &'static str)>,
    year: i64,
    month: i64,
    day: i64,
    name: &'static str,
) {
    if (1..=12).contains(&month) && day >= 1 && day <= days_in_month(year, month) {
        out.push((days_from_civil(year, month, day), name));
    }
}

/// `n`-th (1-based) `weekday` (0 = Monday) of a month as a day number.
fn nth_weekday(year: i64, month: i64, weekday: i64, n: i64) -> Option<i64> {
    if n < 1 {
        return None;
    }
    let first = days_from_civil(year, month, 1);
    let offset = (weekday - weekday_from_days(first)).rem_euclid(7);
    let day = 1 + offset + 7 * (n - 1);
    if day > days_in_month(year, month) {
        None
    } else {
        Some(days_from_civil(year, month, day))
    }
}

/// Last `weekday` (0 = Monday) of a month as a day number.
fn last_weekday(year: i64, month: i64, weekday: i64) -> Option<i64> {
    let last_day = days_in_month(year, month);
    if last_day == 0 {
        return None;
    }
    let last = days_from_civil(year, month, last_day);
    let back = (weekday_from_days(last) - weekday).rem_euclid(7);
    Some(last - back)
}

/// Approximate equinox day of March (spring) or September (autumn).
///
/// Uses the formula behind the Japanese calendar:
/// `floor(20.8431 + 0.242194 * (y - 1980) - floor((y - 1980) / 4))` for the
/// spring equinox, with `23.2488` as the base for the autumn one. It is tuned
/// for 1980-2099, so outside that window it is only a rough approximation;
/// days that do not form a valid date are dropped.
fn equinox_day(year: i64, spring: bool) -> Option<u32> {
    let offset = (year - 1980) as f64;
    let base = if spring { 20.8431 } else { 23.2488 };
    let day = (base + 0.242194 * offset - (offset / 4.0).floor()).floor();
    u32::try_from(day as i64)
        .ok()
        .filter(|day| (1..=31).contains(day))
}

/// Monday as a weekday number.
const MONDAY: i64 = 0;
/// Thursday as a weekday number.
const THURSDAY: i64 = 3;

/// Japanese national holidays for a year (current law).
fn jp_holidays(year: i64) -> Vec<(i64, &'static str)> {
    let mut out = Vec::with_capacity(16);
    for (month, day, name) in [
        (1, 1, "元日"),
        (2, 11, "建国記念の日"),
        (2, 23, "天皇誕生日"),
        (4, 29, "昭和の日"),
        (5, 3, "憲法記念日"),
        (5, 4, "みどりの日"),
        (5, 5, "こどもの日"),
        (8, 11, "山の日"),
        (11, 3, "文化の日"),
        (11, 23, "勤労感謝の日"),
    ] {
        push_date(&mut out, year, month, day, name);
    }
    // Happy Monday holidays.
    for (month, weekday, n, name) in [
        (1, MONDAY, 2, "成人の日"),
        (7, MONDAY, 3, "海の日"),
        (9, MONDAY, 3, "敬老の日"),
        (10, MONDAY, 2, "スポーツの日"),
    ] {
        if let Some(date) = nth_weekday(year, month, weekday, n) {
            out.push((date, name));
        }
    }
    if let Some(day) = equinox_day(year, true) {
        push_date(&mut out, year, 3, i64::from(day), "春分の日");
    }
    if let Some(day) = equinox_day(year, false) {
        push_date(&mut out, year, 9, i64::from(day), "秋分の日");
    }
    out
}

/// United States federal-style holidays for a year.
fn us_holidays(year: i64) -> Vec<(i64, &'static str)> {
    let mut out = Vec::with_capacity(10);
    for (month, day, name) in [
        (1, 1, "New Year"),
        (7, 4, "Independence Day"),
        (11, 11, "Veterans Day"),
        (12, 25, "Christmas"),
    ] {
        push_date(&mut out, year, month, day, name);
    }
    for (month, weekday, n, name) in [
        (1, MONDAY, 3, "MLK Day"),
        (2, MONDAY, 3, "Presidents Day"),
        (9, MONDAY, 1, "Labor Day"),
        (10, MONDAY, 2, "Columbus Day"),
        (11, THURSDAY, 4, "Thanksgiving"),
    ] {
        if let Some(date) = nth_weekday(year, month, weekday, n) {
            out.push((date, name));
        }
    }
    // Memorial Day is the last Monday of May.
    if let Some(date) = last_weekday(year, 5, MONDAY) {
        out.push((date, "Memorial Day"));
    }
    out
}

/// Lunisolar Chinese festivals as `(year, Spring Festival, Dragon Boat, Mid-Autumn)` month/day pairs.
///
/// The Chinese lunar calendar cannot be derived from the Gregorian one, so
/// these festivals are tabulated. Outside this table they are omitted from
/// `holiday_cn`.
type CnLunarEntry = (i64, (u32, u32), (u32, u32), (u32, u32));

const CN_LUNAR: &[CnLunarEntry] = &[
    (2000, (2, 5), (6, 6), (9, 12)),
    (2001, (1, 24), (6, 25), (10, 1)),
    (2002, (2, 12), (6, 15), (9, 21)),
    (2003, (2, 1), (6, 4), (9, 11)),
    (2004, (1, 22), (6, 22), (9, 28)),
    (2005, (2, 9), (6, 11), (9, 18)),
    (2006, (1, 29), (5, 31), (10, 6)),
    (2007, (2, 18), (6, 19), (9, 25)),
    (2008, (2, 7), (6, 8), (9, 14)),
    (2009, (1, 26), (5, 28), (10, 3)),
    (2010, (2, 14), (6, 16), (9, 22)),
    (2011, (2, 3), (6, 6), (9, 12)),
    (2012, (1, 23), (6, 23), (9, 30)),
    (2013, (2, 10), (6, 12), (9, 19)),
    (2014, (1, 31), (6, 2), (9, 8)),
    (2015, (2, 19), (6, 20), (9, 27)),
    (2016, (2, 8), (6, 9), (9, 15)),
    (2017, (1, 28), (5, 30), (10, 4)),
    (2018, (2, 16), (6, 18), (9, 24)),
    (2019, (2, 5), (6, 7), (9, 13)),
    (2020, (1, 25), (6, 25), (10, 1)),
    (2021, (2, 12), (6, 14), (9, 21)),
    (2022, (2, 1), (6, 3), (9, 10)),
    (2023, (1, 22), (6, 22), (9, 29)),
    (2024, (2, 10), (6, 10), (9, 17)),
    (2025, (1, 29), (5, 31), (10, 6)),
    (2026, (2, 17), (6, 19), (9, 25)),
    (2027, (2, 6), (6, 9), (9, 15)),
    (2028, (1, 26), (5, 28), (10, 3)),
    (2029, (2, 13), (6, 16), (9, 22)),
    (2030, (2, 3), (6, 5), (9, 12)),
];

/// Tabulated lunar festivals of a year, when available.
type LunarFestivals = ((i64, i64), (i64, i64), (i64, i64));

fn cn_lunar(year: i64) -> Option<LunarFestivals> {
    // The table is sorted by year, so a binary search is enough.
    CN_LUNAR
        .binary_search_by_key(&year, |entry| entry.0)
        .ok()
        .map(|i| {
            let (_, spring, dragon, autumn) = CN_LUNAR[i];
            (
                (i64::from(spring.0), i64::from(spring.1)),
                (i64::from(dragon.0), i64::from(dragon.1)),
                (i64::from(autumn.0), i64::from(autumn.1)),
            )
        })
}

/// Day of Qingming (early April) for 2000-2099.
///
/// `floor(Y * 0.2422 + 4.81) - floor(Y / 4)` with `Y = year % 100` is the
/// standard 21st-century approximation of the solar term.
fn qingming_day(year: i64) -> Option<u32> {
    if !(2000..=2099).contains(&year) {
        return None;
    }
    let y = (year % 100) as f64;
    let day = (y * 0.2422 + 4.81).floor() - (y / 4.0).floor();
    u32::try_from(day as i64)
        .ok()
        .filter(|day| (1..=31).contains(day))
}

/// Major Chinese festivals for a year.
fn cn_holidays(year: i64) -> Vec<(i64, &'static str)> {
    let mut out = Vec::with_capacity(6);
    push_date(&mut out, year, 1, 1, "元旦");
    if let Some((spring, dragon, autumn)) = cn_lunar(year) {
        push_date(&mut out, year, spring.0, spring.1, "春節");
        push_date(&mut out, year, dragon.0, dragon.1, "端午");
        push_date(&mut out, year, autumn.0, autumn.1, "中秋");
    }
    if let Some(day) = qingming_day(year) {
        push_date(&mut out, year, 4, i64::from(day), "清明");
    }
    push_date(&mut out, year, 10, 1, "国慶節");
    out
}

// ---------------------------------------------------------------------------
// Per-thread cache
// ---------------------------------------------------------------------------

/// A sorted holiday list as `(unix day number, name)`.
type HolidayList = Arc<Vec<(i64, &'static str)>>;

/// Years kept per country before the cache is reset: memory stays bounded
/// even on a full 1-9999 sweep, while ordinary queries keep their hits.
const MAX_CACHED_YEARS: usize = 1024;

std::thread_local! {
    /// One map per country: year -> sorted holiday list.
    static CACHES: RefCell<[HashMap<i64, HolidayList>; 3]> =
        RefCell::new(std::array::from_fn(|_| HashMap::new()));
}

/// All holidays of a country for a year, sorted by date.
///
/// The list is computed once per (thread, country, year) and shared through
/// an `Arc`; later calls only clone the pointer.
fn holidays(year: i64, country: Country) -> Option<HolidayList> {
    if !year_in_range(year) {
        return None;
    }
    let slot = country.index();
    if let Some(list) = CACHES.with(|cache| cache.borrow()[slot].get(&year).cloned()) {
        return Some(list);
    }
    let mut list = match country {
        Country::Jp => jp_holidays(year),
        Country::Us => us_holidays(year),
        Country::Cn => cn_holidays(year),
    };
    list.sort_by_key(|(day, _)| *day);
    let list = Arc::new(list);
    CACHES.with(|cache| {
        let mut caches = cache.borrow_mut();
        let map = &mut caches[slot];
        if map.len() >= MAX_CACHED_YEARS {
            map.clear();
        }
        map.insert(year, Arc::clone(&list));
    });
    Some(list)
}

// ---------------------------------------------------------------------------
// Formatting
// ---------------------------------------------------------------------------

/// Append `YYYY-MM-DD` for a day number (the same text as chrono's
/// `%Y-%m-%d`).
fn push_ymd(out: &mut String, days: i64) {
    let (year, month, day) = civil_from_days(days);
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

/// Exact capacity of the formatted list: `YYYY-MM-DD` (10 bytes), `:`,
/// the name, and one `|` between entries.
fn list_capacity(list: &[(i64, &'static str)]) -> usize {
    let entries: usize = list.iter().map(|(_, name)| 11 + name.len()).sum();
    if list.is_empty() {
        0
    } else {
        entries + list.len() - 1
    }
}

/// `date:name` entries joined by `|`.
fn format_list(list: &[(i64, &'static str)]) -> String {
    let mut out = String::with_capacity(list_capacity(list));
    for (i, (day, name)) in list.iter().enumerate() {
        if i > 0 {
            out.push('|');
        }
        push_ymd(&mut out, *day);
        out.push(':');
        out.push_str(name);
    }
    out
}

/// Japanese national holidays as `date:name|...`.
pub fn holiday_jp(year: i64) -> Option<String> {
    holidays(year, Country::Jp).map(|list| format_list(&list))
}

/// United States holidays as `date:name|...`.
pub fn holiday_us(year: i64) -> Option<String> {
    holidays(year, Country::Us).map(|list| format_list(&list))
}

/// Major Chinese festivals as `date:name|...`.
pub fn holiday_cn(year: i64) -> Option<String> {
    holidays(year, Country::Cn).map(|list| format_list(&list))
}

/// 1 when the UTC date of `ts` is a holiday of `country`, 0 otherwise.
pub fn is_holiday(ts: i64, country: &str) -> Option<i64> {
    let country = parse_country(country)?;
    let days = to_days(ts)?;
    let (year, _, _) = civil_from_days(days);
    let list = holidays(year, country)?;
    // At most ~20 entries per year, so a linear scan beats a binary search.
    Some(if list.iter().any(|(holiday, _)| *holiday == days) {
        1
    } else {
        0
    })
}

/// Holidays of `country` in the inclusive date range `[start_ts, end_ts]`.
///
/// Returns the empty string when the range contains no holiday, and `NULL`
/// when the range is reversed or an endpoint is outside years 1-9999.
pub fn holidays_between(start_ts: i64, end_ts: i64, country: &str) -> Option<String> {
    let country = parse_country(country)?;
    let start = to_days(start_ts)?;
    let end = to_days(end_ts)?;
    if start > end {
        return None;
    }
    let start_year = year_from_days(start);
    let end_year = year_from_days(end);
    if !year_in_range(start_year) || !year_in_range(end_year) {
        return None;
    }
    let mut entries = Vec::new();
    for year in start_year..=end_year {
        let list = holidays(year, country)?;
        for &(day, name) in list.iter() {
            if day >= start && day <= end {
                entries.push((day, name));
            }
        }
    }
    Some(format_list(&entries))
}

/// First holiday of `country` strictly after the day of `ts` as `date:name`.
pub fn next_holiday(ts: i64, country: &str) -> Option<String> {
    let country = parse_country(country)?;
    let days = to_days(ts)?;
    let start_year = year_from_days(days);
    for year in start_year..=MAX_YEAR {
        let list = holidays(year, country)?;
        if let Some(&(day, name)) = list.iter().find(|(day, _)| *day > days) {
            let mut out = String::with_capacity(12 + name.len());
            push_ymd(&mut out, day);
            out.push(':');
            out.push_str(name);
            return Some(out);
        }
    }
    None
}

/// Number of holidays of `country` in `year`.
pub fn holiday_count(year: i64, country: &str) -> Option<i64> {
    let country = parse_country(country)?;
    Some(holidays(year, country)?.len() as i64)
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

    /// `cast(strftime('%s','<date>') as integer)` for a UTC date literal.
    fn ts(date: &str) -> String {
        format!("cast(strftime('%s','{date}') as integer)")
    }

    #[test]
    fn day_number_bounds_cover_the_supported_years() {
        assert_eq!(days_from_civil(MIN_YEAR, 1, 1), MIN_DAY);
        assert_eq!(days_from_civil(MAX_YEAR, 12, 31), MAX_DAY);
    }

    #[test]
    fn holiday_jp_matches_the_2026_calendar() -> rusqlite::Result<()> {
        let db = setup()?;
        let expected = "2026-01-01:元日|2026-01-12:成人の日|2026-02-11:建国記念の日|2026-02-23:天皇誕生日|2026-03-20:春分の日|2026-04-29:昭和の日|2026-05-03:憲法記念日|2026-05-04:みどりの日|2026-05-05:こどもの日|2026-07-20:海の日|2026-08-11:山の日|2026-09-21:敬老の日|2026-09-23:秋分の日|2026-10-12:スポーツの日|2026-11-03:文化の日|2026-11-23:勤労感謝の日";
        assert_eq!(
            text_at(&db, "select holiday_jp(2026)")?,
            Some(expected.to_string())
        );
        // Years outside 1-9999 yield NULL.
        assert_eq!(text_at(&db, "select holiday_jp(0)")?, None);
        assert_eq!(text_at(&db, "select holiday_jp(10000)")?, None);
        Ok(())
    }

    #[test]
    fn holiday_us_matches_the_2026_calendar() -> rusqlite::Result<()> {
        let db = setup()?;
        let expected = "2026-01-01:New Year|2026-01-19:MLK Day|2026-02-16:Presidents Day|2026-05-25:Memorial Day|2026-07-04:Independence Day|2026-09-07:Labor Day|2026-10-12:Columbus Day|2026-11-11:Veterans Day|2026-11-26:Thanksgiving|2026-12-25:Christmas";
        assert_eq!(
            text_at(&db, "select holiday_us(2026)")?,
            Some(expected.to_string())
        );
        Ok(())
    }

    #[test]
    fn holiday_cn_mixes_fixed_and_lunisolar_festivals() -> rusqlite::Result<()> {
        let db = setup()?;
        let expected =
            "2026-01-01:元旦|2026-02-17:春節|2026-04-05:清明|2026-06-19:端午|2026-09-25:中秋|2026-10-01:国慶節";
        assert_eq!(
            text_at(&db, "select holiday_cn(2026)")?,
            Some(expected.to_string())
        );
        // Outside the lunar table only the fixed festivals remain.
        let fixed = "1999-01-01:元旦|1999-10-01:国慶節";
        assert_eq!(
            text_at(&db, "select holiday_cn(1999)")?,
            Some(fixed.to_string())
        );
        Ok(())
    }

    #[test]
    fn is_holiday_flags_dates_by_country() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            int_at(
                &db,
                &format!("select is_holiday({}, 'jp')", ts("2026-01-01"))
            )?,
            Some(1)
        );
        assert_eq!(
            int_at(
                &db,
                &format!("select is_holiday({}, 'jp')", ts("2026-01-02"))
            )?,
            Some(0)
        );
        assert_eq!(
            int_at(
                &db,
                &format!("select is_holiday({}, 'us')", ts("2026-07-04"))
            )?,
            Some(1)
        );
        assert_eq!(
            int_at(
                &db,
                &format!("select is_holiday({}, 'cn')", ts("2026-10-01"))
            )?,
            Some(1)
        );
        // Country codes are case-insensitive.
        assert_eq!(
            int_at(
                &db,
                &format!("select is_holiday({}, 'JP')", ts("2026-01-01"))
            )?,
            Some(1)
        );
        // Unknown countries and out-of-range timestamps yield NULL.
        assert_eq!(
            int_at(
                &db,
                &format!("select is_holiday({}, 'de')", ts("2026-01-01"))
            )?,
            None
        );
        assert_eq!(
            int_at(&db, "select is_holiday(9223372036854775807, 'jp')")?,
            None
        );
        Ok(())
    }

    #[test]
    fn holidays_between_filters_and_validates_ranges() -> rusqlite::Result<()> {
        let db = setup()?;
        // The range crosses the year boundary and keeps only dates inside it.
        assert_eq!(
            text_at(
                &db,
                &format!(
                    "select holidays_between({}, {}, 'jp')",
                    ts("2025-12-20"),
                    ts("2026-01-15")
                )
            )?,
            Some("2026-01-01:元日|2026-01-12:成人の日".to_string())
        );
        // A range without holidays is the empty string.
        assert_eq!(
            text_at(
                &db,
                &format!(
                    "select holidays_between({}, {}, 'jp')",
                    ts("2026-01-02"),
                    ts("2026-01-11")
                )
            )?,
            Some(String::new())
        );
        // A reversed range is NULL.
        assert_eq!(
            text_at(
                &db,
                &format!(
                    "select holidays_between({}, {}, 'jp')",
                    ts("2026-01-15"),
                    ts("2026-01-10")
                )
            )?,
            None
        );
        Ok(())
    }

    #[test]
    fn next_holiday_returns_the_following_entry() -> rusqlite::Result<()> {
        let db = setup()?;
        // Strictly after the day of ts, even on a holiday.
        assert_eq!(
            text_at(
                &db,
                &format!("select next_holiday({}, 'jp')", ts("2026-01-01 12:00:00"))
            )?,
            Some("2026-01-12:成人の日".to_string())
        );
        // The search crosses the year boundary.
        assert_eq!(
            text_at(
                &db,
                &format!("select next_holiday({}, 'jp')", ts("2025-12-31"))
            )?,
            Some("2026-01-01:元日".to_string())
        );
        assert_eq!(
            text_at(
                &db,
                &format!("select next_holiday({}, 'us')", ts("2026-12-26"))
            )?,
            Some("2027-01-01:New Year".to_string())
        );
        Ok(())
    }

    #[test]
    fn holiday_count_counts_entries_per_year() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(int_at(&db, "select holiday_count(2026, 'jp')")?, Some(16));
        assert_eq!(int_at(&db, "select holiday_count(2026, 'us')")?, Some(10));
        assert_eq!(int_at(&db, "select holiday_count(2026, 'cn')")?, Some(6));
        assert_eq!(int_at(&db, "select holiday_count(0, 'jp')")?, None);
        assert_eq!(int_at(&db, "select holiday_count(2026, 'xx')")?, None);
        Ok(())
    }
}

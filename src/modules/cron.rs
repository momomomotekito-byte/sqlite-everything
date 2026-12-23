//! Cron expression helpers (cron feature).
//!
//! Scalar functions: cron_valid, cron_fields, cron_expand, cron_describe,
//! cron_matches, cron_matches_day, cron_next, cron_prev, cron_next_n,
//! cron_prev_n, cron_next_day.
//!
//! Expressions use the classic five fields: minute hour day-of-month month
//! day-of-week. Every field accepts "*", single numbers, ranges ("9-17"),
//! lists ("1,15,30") and steps ("*/15", "9-17/2"). Weekday 0 is Sunday; 7 is
//! accepted as an alias for Sunday. Timestamps are UNIX seconds interpreted in
//! UTC and matching has minute resolution (seconds are ignored).
//! cron_next and cron_prev return minute-aligned timestamps, strictly after
//! and before the given one, and give up after searching eight years - enough
//! to reach the next 29 February even across a skipped century leap year
//! (e.g. 1896 -> 1904 or 2096 -> 2104).
//! When both day-of-month and day-of-week are restricted, a day matches if
//! either field matches (classic Vixie cron behavior).
//! cron_next_day returns the first midnight whose date is selected, strictly
//! after the date of the given timestamp; time-of-day fields are ignored.

use crate::util::{flags, int, s};
use chrono::{DateTime, Datelike, NaiveDate, Timelike, Utc};
use std::cell::RefCell;
use std::fmt::Write as _;

/// How far cron_next / cron_prev search before giving up. Eight years is
/// enough to reach the next 29 February across a skipped century leap year.
const SEARCH_SECONDS: i64 = 366 * 8 * 86_400;

/// Upper bound on the number of timestamps returned by cron_next_n / cron_prev_n.
const MAX_SEQUENCE: i64 = 1000;

/// Parsed expressions remembered per thread by the parse cache.
const PARSE_CACHE_LEN: usize = 8;

/// Parsed five-field cron expression. Each field is a bit set where bit N
/// means "value N is selected", so matching is a handful of bit tests and
/// parsing needs no heap allocation for the values themselves.
#[derive(Clone, Copy)]
struct Cron {
    /// Minutes 0-59.
    minutes: u64,
    /// Hours 0-23.
    hours: u64,
    /// Days of month 1-31.
    dom: u64,
    /// Months 1-12.
    months: u64,
    /// Days of week 0-6; Sunday is 0 and 7 has been folded onto it.
    dow: u64,
}

impl Cron {
    /// Parse "min hour dom mon dow"; None when the expression is malformed.
    fn parse(expr: &str) -> Option<Cron> {
        let mut parts = expr.split_whitespace();
        let minutes = parse_field(parts.next()?, 0, 59)?;
        let hours = parse_field(parts.next()?, 0, 23)?;
        let dom = parse_field(parts.next()?, 1, 31)?;
        let months = parse_field(parts.next()?, 1, 12)?;
        let mut dow = parse_field(parts.next()?, 0, 7)?;
        if parts.next().is_some() {
            return None;
        }
        // 7 is an alias for Sunday, so fold it onto 0.
        if dow & (1u64 << 7) != 0 {
            dow = (dow & !(1u64 << 7)) | 1;
        }
        Some(Cron {
            minutes,
            hours,
            dom,
            months,
            dow,
        })
    }

    /// Whether the calendar day of `dt` is selected.
    fn day_matches(&self, dt: &DateTime<Utc>) -> bool {
        let dom_ok = self.dom & (1u64 << dt.day()) != 0;
        let dow_ok = self.dow & (1u64 << dt.weekday().num_days_from_sunday()) != 0;
        // A field is "restricted" when it does not cover its whole range; a
        // field that covers everything behaves exactly like "*".
        let dom_restricted = self.dom.count_ones() != 31;
        let dow_restricted = self.dow.count_ones() != 7;
        if dom_restricted && dow_restricted {
            // Classic Vixie cron: both restricted means OR.
            dom_ok || dow_ok
        } else {
            dom_ok && dow_ok
        }
    }

    /// Whether minute, hour, month and day of `dt` are selected.
    fn matches(&self, dt: &DateTime<Utc>) -> bool {
        self.minutes & (1u64 << dt.minute()) != 0
            && self.hours & (1u64 << dt.hour()) != 0
            && self.months & (1u64 << dt.month()) != 0
            && self.day_matches(dt)
    }

    /// Expanded fields as "min=.. hour=.. dom=.. mon=.. dow=..".
    fn fields_string(&self) -> String {
        let mut out = String::with_capacity(256);
        out.push_str("min=");
        push_values(&mut out, self.minutes);
        out.push_str(" hour=");
        push_values(&mut out, self.hours);
        out.push_str(" dom=");
        push_values(&mut out, self.dom);
        out.push_str(" mon=");
        push_values(&mut out, self.months);
        out.push_str(" dow=");
        push_values(&mut out, self.dow);
        out
    }

    /// Expanded values of one named field; None for an unknown field name.
    fn expand(&self, field: &str) -> Option<String> {
        // Compared case-insensitively against static names instead of
        // lowercasing into a fresh String on every call.
        let key = field.trim();
        let mask = if key.eq_ignore_ascii_case("minute")
            || key.eq_ignore_ascii_case("min")
            || key == "0"
        {
            self.minutes
        } else if key.eq_ignore_ascii_case("hour") || key == "1" {
            self.hours
        } else if key.eq_ignore_ascii_case("dom")
            || key.eq_ignore_ascii_case("day")
            || key.eq_ignore_ascii_case("day-of-month")
            || key == "2"
        {
            self.dom
        } else if key.eq_ignore_ascii_case("month") || key.eq_ignore_ascii_case("mon") || key == "3"
        {
            self.months
        } else if key.eq_ignore_ascii_case("dow")
            || key.eq_ignore_ascii_case("weekday")
            || key.eq_ignore_ascii_case("day-of-week")
            || key == "4"
        {
            self.dow
        } else {
            return None;
        };
        let mut out = String::with_capacity(mask.count_ones() as usize * 3 + 1);
        push_values(&mut out, mask);
        Some(out)
    }

    /// Short English description of the schedule.
    fn describe(&self) -> String {
        let all_minutes = self.minutes.count_ones() == 60;
        let all_hours = self.hours.count_ones() == 24;
        let all_dom = self.dom.count_ones() == 31;
        let all_months = self.months.count_ones() == 12;
        let all_dow = self.dow.count_ones() == 7;

        let mut out = String::with_capacity(96);
        if all_minutes && all_hours {
            out.push_str("Every minute");
        } else if all_minutes {
            out.push_str("Every minute during hour ");
            out.push_str(&ranges(&mask_values(self.hours)));
        } else {
            match (lone(self.minutes), lone(self.hours)) {
                (Some(m), Some(h)) => {
                    let _ = write!(out, "At {h:02}:{m:02}");
                }
                (Some(m), None) if all_hours => {
                    let _ = write!(out, "At minute {m} of every hour");
                }
                (Some(m), None) => {
                    let _ = write!(
                        out,
                        "At minute {m} past hour {}",
                        ranges(&mask_values(self.hours))
                    );
                }
                (None, _) if all_hours => {
                    let _ = write!(
                        out,
                        "At minute {} of every hour",
                        ranges(&mask_values(self.minutes))
                    );
                }
                _ => {
                    let _ = write!(
                        out,
                        "At minute {} past hour {}",
                        ranges(&mask_values(self.minutes)),
                        ranges(&mask_values(self.hours))
                    );
                }
            }
        }

        if !all_dom && !all_dow {
            let _ = write!(
                out,
                " on day-of-month {} or on {}",
                ranges(&mask_values(self.dom)),
                weekday_list(&mask_values(self.dow))
            );
        } else if !all_dom {
            let _ = write!(out, " on day-of-month {}", ranges(&mask_values(self.dom)));
        } else if !all_dow {
            let _ = write!(out, " on {}", weekday_list(&mask_values(self.dow)));
        }
        if !all_months {
            let _ = write!(out, " in {}", month_list(&mask_values(self.months)));
        }
        out
    }
}

/// Expand one field into a bit set; None when it is malformed.
fn parse_field(spec: &str, min: u32, max: u32) -> Option<u64> {
    if spec.is_empty() {
        return None;
    }
    let mut mask = 0u64;
    for part in spec.split(',') {
        if part.is_empty() {
            return None;
        }
        let (base, step) = match part.split_once('/') {
            Some((base, step)) => (base, Some(parse_number(step)?)),
            None => (part, None),
        };
        if step == Some(0) {
            return None;
        }
        let (lo, hi) = if base == "*" {
            (min, max)
        } else if let Some((a, b)) = base.split_once('-') {
            let a = parse_number(a)?;
            let b = parse_number(b)?;
            if a < min || b > max || a > b {
                return None;
            }
            (a, b)
        } else {
            let a = parse_number(base)?;
            if a < min || a > max {
                return None;
            }
            // "N/step" means N..max; a bare "N" means just N.
            (a, if step.is_some() { max } else { a })
        };
        let step = step.map_or(1, |value| value);
        let mut v = lo;
        loop {
            if v < 64 {
                mask |= 1u64 << v;
            }
            match v.checked_add(step) {
                Some(next) if next <= hi => v = next,
                _ => break,
            }
        }
    }
    if mask == 0 {
        return None;
    }
    Some(mask)
}

/// Parse a plain decimal field value; None for empty, non-digit or
/// overflowing text.
fn parse_number(text: &str) -> Option<u32> {
    if text.is_empty() {
        return None;
    }
    let mut value: u32 = 0;
    for b in text.bytes() {
        if !b.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add(u32::from(b - b'0'))?;
    }
    Some(value)
}

thread_local! {
    /// Recently parsed expressions, most recently used first. Parsing is a
    /// pure function of the expression text, so the cache can never change
    /// results; it exists because a table scan calls cron_matches with the
    /// same expression on every row.
    static PARSE_CACHE: RefCell<Vec<(String, Cron)>> = RefCell::new(Vec::new());
}

/// Parse `expr`, reusing a recently parsed identical expression when possible.
fn parse_cached(expr: &str) -> Option<Cron> {
    PARSE_CACHE.with(|cell| {
        let mut cache = match cell.try_borrow_mut() {
            Ok(cache) => cache,
            // A re-entrant call (nested SQL callback) is possible in
            // principle; parsing directly is always correct.
            Err(_) => return Cron::parse(expr),
        };
        if let Some(pos) = cache.iter().position(|(key, _)| key == expr) {
            let entry = cache.remove(pos);
            let cron = entry.1;
            cache.insert(0, entry);
            return Some(cron);
        }
        let cron = Cron::parse(expr)?;
        if cache.len() >= PARSE_CACHE_LEN {
            cache.pop();
        }
        cache.insert(0, (expr.to_string(), cron));
        Some(cron)
    })
}

/// Append the ascending values of `mask` as a comma-separated list.
fn push_values(out: &mut String, mask: u64) {
    let mut rest = mask;
    let mut first = true;
    while rest != 0 {
        if !first {
            out.push(',');
        }
        first = false;
        let _ = write!(out, "{}", rest.trailing_zeros());
        rest &= rest - 1;
    }
}

/// Ascending values of `mask` as a vector.
fn mask_values(mask: u64) -> Vec<u32> {
    let mut out = Vec::with_capacity(mask.count_ones() as usize);
    let mut rest = mask;
    while rest != 0 {
        out.push(rest.trailing_zeros());
        rest &= rest - 1;
    }
    out
}

/// The single value of a bit set, if there is exactly one.
fn lone(mask: u64) -> Option<u32> {
    if mask.count_ones() == 1 {
        Some(mask.trailing_zeros())
    } else {
        None
    }
}

/// Consecutive runs of a sorted value list as (start, end) pairs.
fn range_groups(values: &[u32]) -> Vec<(u32, u32)> {
    let mut groups = Vec::new();
    let mut iter = values.iter().copied();
    if let Some(first) = iter.next() {
        let mut start = first;
        let mut end = first;
        for value in iter {
            if end.checked_add(1) == Some(value) {
                end = value;
            } else {
                groups.push((start, end));
                start = value;
                end = value;
            }
        }
        groups.push((start, end));
    }
    groups
}

/// Value list with consecutive runs collapsed: "1,2,3,5" -> "1-3,5".
fn ranges(values: &[u32]) -> String {
    range_groups(values)
        .into_iter()
        .map(|(start, end)| {
            if start == end {
                start.to_string()
            } else {
                format!("{start}-{end}")
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

const WEEKDAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

const MONTH_NAMES: [&str; 12] = [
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

/// One entry of a named list, or "first-last" for a run.
fn name_range(names: &[&str], start: u32, end: u32) -> String {
    let first = names.get(start as usize).copied().unwrap_or("?");
    let last = names.get(end as usize).copied().unwrap_or("?");
    if start == end {
        first.to_string()
    } else {
        format!("{first}-{last}")
    }
}

fn weekday_list(dow: &[u32]) -> String {
    range_groups(dow)
        .into_iter()
        .map(|(start, end)| name_range(&WEEKDAYS, start, end))
        .collect::<Vec<_>>()
        .join(",")
}

fn month_list(months: &[u32]) -> String {
    range_groups(months)
        .into_iter()
        .map(|(start, end)| {
            name_range(&MONTH_NAMES, start.saturating_sub(1), end.saturating_sub(1))
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// UTC datetime for a UNIX timestamp; None outside chrono's range.
fn dt(ts: i64) -> Option<DateTime<Utc>> {
    DateTime::from_timestamp(ts, 0)
}

/// 1 when `ts` falls inside a matching minute, else 0.
fn match_ts(expr: &str, ts: i64) -> i64 {
    match parse_cached(expr).and_then(|c| dt(ts).map(|d| c.matches(&d))) {
        Some(true) => 1,
        _ => 0,
    }
}

/// 1 when the date of `ts` is selected (time of day ignored), else 0.
fn match_day_ts(expr: &str, ts: i64) -> i64 {
    match parse_cached(expr)
        .and_then(|c| dt(ts).map(|d| c.months & (1u64 << d.month()) != 0 && c.day_matches(&d)))
    {
        Some(true) => 1,
        _ => 0,
    }
}

/// First whole minute strictly after `from`.
fn align_next_minute(from: i64) -> Option<i64> {
    let t = from.checked_add(1)?;
    let rem = t.rem_euclid(60);
    if rem == 0 {
        Some(t)
    } else {
        t.checked_add(60 - rem)
    }
}

/// Last whole minute strictly before `from`.
fn align_prev_minute(from: i64) -> Option<i64> {
    let t = from.checked_sub(1)?;
    t.checked_sub(t.rem_euclid(60))
}

/// Seconds elapsed since midnight of `d`'s date.
fn into_day(d: &DateTime<Utc>) -> i64 {
    i64::from(d.hour()) * 3600 + i64::from(d.minute()) * 60 + i64::from(d.second())
}

/// Seconds elapsed since the start of `d`'s hour.
fn into_hour(d: &DateTime<Utc>) -> i64 {
    i64::from(d.minute()) * 60 + i64::from(d.second())
}

/// Start (00:00) of the following day.
fn next_day_start(t: i64, d: &DateTime<Utc>) -> Option<i64> {
    t.checked_add(86_400 - into_day(d))
}

/// Last minute (23:59) of the previous day.
fn prev_day_end(t: i64, d: &DateTime<Utc>) -> Option<i64> {
    t.checked_sub(into_day(d) + 60)
}

/// Start of the following hour.
fn next_hour_start(t: i64, d: &DateTime<Utc>) -> Option<i64> {
    t.checked_add(3600 - into_hour(d))
}

/// Last minute of the previous hour.
fn prev_hour_end(t: i64, d: &DateTime<Utc>) -> Option<i64> {
    t.checked_sub(into_hour(d) + 60)
}

/// Start (00:00 on the 1st) of the following month.
fn next_month_start(t: i64, d: &DateTime<Utc>) -> Option<i64> {
    let (year, month) = if d.month() == 12 {
        (d.year().checked_add(1)?, 1)
    } else {
        (d.year(), d.month() + 1)
    };
    let first = NaiveDate::from_ymd_opt(year, month, 1)?;
    let days = (first - d.date_naive()).num_days();
    t.checked_add(days.checked_mul(86_400)? - into_day(d))
}

/// Last minute of the previous month.
fn prev_month_end(t: i64, d: &DateTime<Utc>) -> Option<i64> {
    let first = NaiveDate::from_ymd_opt(d.year(), d.month(), 1)?;
    let days = (d.date_naive() - first).num_days();
    t.checked_sub(days.checked_mul(86_400)? + into_day(d) + 60)
}

/// Number of days in a month of the proleptic Gregorian calendar.
fn month_len(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Bit mask of the days (bits 1..=month length) of `d`'s month whose date
/// matches, using the same restriction rules as `day_matches`.
fn matching_days(d: &DateTime<Utc>, cron: &Cron) -> u64 {
    let len = month_len(d.year(), d.month());
    let today_dow = d.weekday().num_days_from_sunday();
    let dom_restricted = cron.dom.count_ones() != 31;
    let dow_restricted = cron.dow.count_ones() != 7;
    let mut mask = 0u64;
    for day in 1..=len {
        let dow = (i64::from(today_dow) + i64::from(day) - i64::from(d.day())).rem_euclid(7) as u32;
        let dom_ok = cron.dom & (1u64 << day) != 0;
        let dow_ok = cron.dow & (1u64 << dow) != 0;
        let ok = if dom_restricted && dow_restricted {
            dom_ok || dow_ok
        } else {
            dom_ok && dow_ok
        };
        if ok {
            mask |= 1u64 << day;
        }
    }
    mask
}

/// Smallest set bit of `mask` strictly greater than `from`.
fn next_bit_after(mask: u64, from: u32) -> Option<u32> {
    if from >= 63 {
        return None;
    }
    let above = (mask >> from) & !1u64;
    if above == 0 {
        None
    } else {
        Some(from + above.trailing_zeros())
    }
}

/// Largest set bit of `mask` strictly smaller than `from`.
fn prev_bit_before(mask: u64, from: u32) -> Option<u32> {
    let below = if from >= 64 {
        mask
    } else {
        mask & ((1u64 << from) - 1)
    };
    if below == 0 {
        None
    } else {
        Some(63 - below.leading_zeros())
    }
}

/// First matching minute strictly after `from`, within SEARCH_SECONDS.
/// Whole months, days and hours that cannot match are skipped, and inside a
/// matching hour the next selected minute comes from a bit trick, so
/// impossible dates cost a few hundred steps instead of half a million.
fn next_match(cron: &Cron, from: i64) -> Option<i64> {
    let mut t = align_next_minute(from)?;
    let limit = from.checked_add(SEARCH_SECONDS)?;
    while t <= limit {
        let d = dt(t)?;
        if cron.months & (1u64 << d.month()) == 0 {
            t = next_month_start(t, &d)?;
            continue;
        }
        if !cron.day_matches(&d) {
            // Jump straight to the next matching day of this month, or to
            // the next month when none is left.
            let days = matching_days(&d, cron);
            let later = days & !((1u64 << (d.day() + 1)) - 1);
            t = if later != 0 {
                let day = later.trailing_zeros();
                t.checked_add(i64::from(day - d.day()) * 86_400 - into_day(&d))?
            } else {
                next_month_start(t, &d)?
            };
            continue;
        }
        let hour = d.hour();
        if cron.hours & (1u64 << hour) == 0 {
            t = match next_bit_after(cron.hours, hour) {
                Some(h) => t.checked_add(i64::from(h - hour) * 3600 - into_hour(&d))?,
                None => next_day_start(t, &d)?,
            };
            continue;
        }
        let minute = d.minute();
        if cron.minutes & (1u64 << minute) == 0 {
            t = match next_bit_after(cron.minutes, minute) {
                Some(m) => t.checked_add(i64::from(m - minute) * 60 - i64::from(d.second()))?,
                None => next_hour_start(t, &d)?,
            };
            continue;
        }
        return Some(t);
    }
    None
}

/// Last matching minute strictly before `from`, within SEARCH_SECONDS.
fn prev_match(cron: &Cron, from: i64) -> Option<i64> {
    let mut t = align_prev_minute(from)?;
    let limit = from.checked_sub(SEARCH_SECONDS)?;
    while t >= limit {
        let d = dt(t)?;
        if cron.months & (1u64 << d.month()) == 0 {
            t = prev_month_end(t, &d)?;
            continue;
        }
        if !cron.day_matches(&d) {
            // Jump straight back to the last matching day of this month, or
            // to the end of the previous month when none is left.
            let days = matching_days(&d, cron);
            let earlier = days & ((1u64 << d.day()) - 1);
            t = if earlier != 0 {
                let day = 63 - earlier.leading_zeros();
                t.checked_sub(
                    i64::from(d.day() - day) * 86_400 + into_day(&d) - 23 * 3600 - 59 * 60,
                )?
            } else {
                prev_month_end(t, &d)?
            };
            continue;
        }
        let hour = d.hour();
        if cron.hours & (1u64 << hour) == 0 {
            t = match prev_bit_before(cron.hours, hour) {
                Some(h) => t.checked_sub(i64::from(hour - h) * 3600 + into_hour(&d) - 59 * 60)?,
                None => prev_day_end(t, &d)?,
            };
            continue;
        }
        let minute = d.minute();
        if cron.minutes & (1u64 << minute) == 0 {
            t = match prev_bit_before(cron.minutes, minute) {
                Some(m) => t.checked_sub(i64::from(minute - m) * 60 + i64::from(d.second()))?,
                None => prev_hour_end(t, &d)?,
            };
            continue;
        }
        return Some(t);
    }
    None
}

/// Midnight of the first selected date strictly after `from`'s date.
fn next_day_match(cron: &Cron, from: i64) -> Option<i64> {
    let d = dt(from)?;
    let mut t = next_day_start(from, &d)?;
    let limit = from.checked_add(SEARCH_SECONDS)?;
    while t <= limit {
        let d = dt(t)?;
        if cron.months & (1u64 << d.month()) == 0 {
            t = next_month_start(t, &d)?;
        } else if !cron.day_matches(&d) {
            t = next_day_start(t, &d)?;
        } else {
            return Some(t);
        }
    }
    None
}

/// "ts1|ts2|..." of up to `n` matches produced by `step`, starting at `from`.
/// None when a positive `n` yields no match at all; an empty string for n <= 0.
fn sequence(cron: &Cron, from: i64, n: i64, step: fn(&Cron, i64) -> Option<i64>) -> Option<String> {
    if n <= 0 {
        return Some(String::new());
    }
    let count = n.min(MAX_SEQUENCE) as usize;
    // Reuse one parsed expression for all n searches; a typical timestamp is
    // ten digits plus a separator.
    let mut out = String::with_capacity(count.saturating_mul(12));
    let mut cursor = from;
    let mut found = 0usize;
    for _ in 0..count {
        match step(cron, cursor) {
            Some(t) => {
                if found > 0 {
                    out.push('|');
                }
                let _ = write!(out, "{t}");
                cursor = t;
                found += 1;
            }
            None => break,
        }
    }
    if found == 0 {
        None
    } else {
        Some(out)
    }
}

/// Register every cron helper on the connection.
pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("cron_valid", 1, flags(), |ctx| {
        Ok(i64::from(parse_cached(&s(ctx, 0)?).is_some()))
    })?;
    db.create_scalar_function("cron_fields", 1, flags(), |ctx| {
        Ok(parse_cached(&s(ctx, 0)?).map(|c| c.fields_string()))
    })?;
    db.create_scalar_function("cron_expand", 2, flags(), |ctx| {
        let expr = s(ctx, 0)?;
        let field = s(ctx, 1)?;
        Ok(parse_cached(&expr).and_then(|c| c.expand(&field)))
    })?;
    db.create_scalar_function("cron_describe", 1, flags(), |ctx| {
        Ok(parse_cached(&s(ctx, 0)?).map(|c| c.describe()))
    })?;
    db.create_scalar_function("cron_matches", 2, flags(), |ctx| {
        let expr = s(ctx, 0)?;
        let ts = int(ctx, 1)?;
        Ok(match_ts(&expr, ts))
    })?;
    db.create_scalar_function("cron_matches_day", 2, flags(), |ctx| {
        let expr = s(ctx, 0)?;
        let ts = int(ctx, 1)?;
        Ok(match_day_ts(&expr, ts))
    })?;
    db.create_scalar_function("cron_next", 2, flags(), |ctx| {
        let expr = s(ctx, 0)?;
        let from = int(ctx, 1)?;
        Ok(parse_cached(&expr).and_then(|c| next_match(&c, from)))
    })?;
    db.create_scalar_function("cron_prev", 2, flags(), |ctx| {
        let expr = s(ctx, 0)?;
        let from = int(ctx, 1)?;
        Ok(parse_cached(&expr).and_then(|c| prev_match(&c, from)))
    })?;
    db.create_scalar_function("cron_next_n", 3, flags(), |ctx| {
        let expr = s(ctx, 0)?;
        let from = int(ctx, 1)?;
        let n = int(ctx, 2)?;
        Ok(parse_cached(&expr).and_then(|c| sequence(&c, from, n, next_match)))
    })?;
    db.create_scalar_function("cron_prev_n", 3, flags(), |ctx| {
        let expr = s(ctx, 0)?;
        let from = int(ctx, 1)?;
        let n = int(ctx, 2)?;
        Ok(parse_cached(&expr).and_then(|c| sequence(&c, from, n, prev_match)))
    })?;
    db.create_scalar_function("cron_next_day", 2, flags(), |ctx| {
        let expr = s(ctx, 0)?;
        let from = int(ctx, 1)?;
        Ok(parse_cached(&expr).and_then(|c| next_day_match(&c, from)))
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn db() -> rusqlite::Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    fn one_i64(db: &Connection, sql: &str) -> rusqlite::Result<i64> {
        db.query_row(sql, (), |row| row.get(0))
    }

    fn one_opt_i64(db: &Connection, sql: &str) -> rusqlite::Result<Option<i64>> {
        db.query_row(sql, (), |row| row.get(0))
    }

    fn one_opt_text(db: &Connection, sql: &str) -> rusqlite::Result<Option<String>> {
        db.query_row(sql, (), |row| row.get(0))
    }

    /// UTC timestamp helper for readable expectations.
    fn ts(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> i64 {
        chrono::NaiveDate::from_ymd_opt(y, mo, d)
            .unwrap()
            .and_hms_opt(h, mi, 0)
            .unwrap()
            .and_utc()
            .timestamp()
    }

    const MONDAY: i64 = 1_704_067_200; // 2024-01-01 00:00:00 UTC

    #[test]
    fn validation() -> rusqlite::Result<()> {
        let db = db()?;
        assert_eq!(one_i64(&db, "SELECT cron_valid('*/15 9-17 * * 1-5')")?, 1);
        assert_eq!(one_i64(&db, "SELECT cron_valid('0 0 1 1 0')")?, 1);
        assert_eq!(one_i64(&db, "SELECT cron_valid('61 * * * *')")?, 0);
        assert_eq!(one_i64(&db, "SELECT cron_valid('* * * *')")?, 0);
        assert_eq!(one_i64(&db, "SELECT cron_valid('*/0 * * * *')")?, 0);
        assert_eq!(one_i64(&db, "SELECT cron_valid('5-1 * * * *')")?, 0);
        Ok(())
    }

    #[test]
    fn field_expansion() -> rusqlite::Result<()> {
        let db = db()?;
        assert_eq!(
            one_opt_text(&db, "SELECT cron_fields('0 0 1 1 0')")?.as_deref(),
            Some("min=0 hour=0 dom=1 mon=1 dow=0")
        );
        assert_eq!(
            one_opt_text(&db, "SELECT cron_fields('*/15 9-17 * * 1-5')")?.as_deref(),
            Some("min=0,15,30,45 hour=9,10,11,12,13,14,15,16,17 \
                  dom=1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31 \
                  mon=1,2,3,4,5,6,7,8,9,10,11,12 dow=1,2,3,4,5")
        );
        // 7 is folded onto Sunday.
        assert_eq!(
            one_opt_text(&db, "SELECT cron_fields('0 0 * * 7')")?.as_deref(),
            Some("min=0 hour=0 \
                  dom=1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31 \
                  mon=1,2,3,4,5,6,7,8,9,10,11,12 dow=0")
        );
        assert_eq!(one_opt_text(&db, "SELECT cron_fields('bogus')")?, None);
        Ok(())
    }

    #[test]
    fn matching() -> rusqlite::Result<()> {
        let db = db()?;
        assert_eq!(
            one_i64(&db, &format!("SELECT cron_matches('0 0 * * 1', {MONDAY})"))?,
            1
        );
        assert_eq!(
            one_i64(&db, &format!("SELECT cron_matches('0 0 * * 0', {MONDAY})"))?,
            0
        );
        assert_eq!(
            one_i64(&db, &format!("SELECT cron_matches('0 0 * * 7', {MONDAY})"))?,
            0
        );
        // Seconds inside the matching minute are ignored.
        assert_eq!(
            one_i64(
                &db,
                &format!("SELECT cron_matches('0 0 * * *', {})", MONDAY + 30)
            )?,
            1
        );
        // Day-of-month and day-of-week are OR-ed when both are restricted:
        // 2024-01-08 is a Monday, not the 15th.
        let next_monday = MONDAY + 7 * 86_400;
        assert_eq!(
            one_i64(
                &db,
                &format!("SELECT cron_matches('0 0 15 * 1', {next_monday})")
            )?,
            1
        );
        assert_eq!(
            one_i64(&db, &format!("SELECT cron_matches('nonsense', {MONDAY})"))?,
            0
        );
        Ok(())
    }

    #[test]
    fn next_and_prev() -> rusqlite::Result<()> {
        let db = db()?;
        assert_eq!(
            one_opt_i64(&db, &format!("SELECT cron_next('0 0 * * *', {MONDAY})"))?,
            Some(MONDAY + 86_400)
        );
        assert_eq!(
            one_opt_i64(&db, &format!("SELECT cron_prev('0 0 * * *', {MONDAY})"))?,
            Some(MONDAY - 86_400)
        );
        // Results are aligned to whole minutes.
        assert_eq!(
            one_opt_i64(&db, "SELECT cron_next('* * * * *', 61)")?,
            Some(120)
        );
        assert_eq!(
            one_opt_i64(&db, "SELECT cron_prev('*/15 * * * *', 900)")?,
            Some(0)
        );
        // Impossible dates give up with NULL after the search window.
        assert_eq!(
            one_opt_i64(&db, &format!("SELECT cron_next('0 0 31 2 *', {MONDAY})"))?,
            None
        );
        assert_eq!(
            one_opt_i64(&db, &format!("SELECT cron_prev('0 0 31 2 *', {MONDAY})"))?,
            None
        );
        assert_eq!(one_opt_i64(&db, "SELECT cron_next('bad', 0)")?, None);
        Ok(())
    }

    #[test]
    fn leap_day_search() -> rusqlite::Result<()> {
        let db = db()?;
        let march_first = ts(2024, 3, 1, 0, 0);
        assert_eq!(
            one_opt_i64(
                &db,
                &format!("SELECT cron_next('0 0 29 2 *', {march_first})")
            )?,
            Some(ts(2028, 2, 29, 0, 0))
        );
        assert_eq!(
            one_opt_i64(
                &db,
                &format!("SELECT cron_prev('0 0 29 2 *', {march_first})")
            )?,
            Some(ts(2024, 2, 29, 0, 0))
        );
        // 2100 is not a leap year, so the next 29 February after 2096 is in
        // 2104 - almost eight years later.
        assert_eq!(
            one_opt_i64(
                &db,
                &format!("SELECT cron_next('0 0 29 2 *', {})", ts(2096, 3, 1, 0, 0))
            )?,
            Some(ts(2104, 2, 29, 0, 0))
        );
        Ok(())
    }

    #[test]
    fn month_and_year_boundaries() -> rusqlite::Result<()> {
        let db = db()?;
        let nye = ts(2024, 12, 31, 23, 59);
        assert_eq!(
            one_opt_i64(&db, &format!("SELECT cron_next('0 0 1 1 *', {nye})"))?,
            Some(ts(2025, 1, 1, 0, 0))
        );
        let feb29 = ts(2024, 2, 29, 23, 59);
        assert_eq!(
            one_opt_i64(&db, &format!("SELECT cron_next('0 0 1 3 *', {feb29})"))?,
            Some(ts(2024, 3, 1, 0, 0))
        );
        let march_first = ts(2024, 3, 1, 0, 0);
        assert_eq!(
            one_opt_i64(
                &db,
                &format!("SELECT cron_prev('59 23 29 2 *', {march_first})")
            )?,
            Some(ts(2024, 2, 29, 23, 59))
        );
        // A yearly schedule: the current match is excluded, so the next and
        // previous ones are a whole year away.
        assert_eq!(
            one_opt_i64(&db, &format!("SELECT cron_next('0 0 1 1 *', {MONDAY})"))?,
            Some(ts(2025, 1, 1, 0, 0))
        );
        assert_eq!(
            one_opt_i64(&db, &format!("SELECT cron_prev('0 0 1 1 *', {MONDAY})"))?,
            Some(ts(2023, 1, 1, 0, 0))
        );
        Ok(())
    }

    #[test]
    fn weekday_alias_and_or_rule() -> rusqlite::Result<()> {
        let db = db()?;
        // 7 is Sunday: the next Sunday after Monday 2024-01-01 is January 7.
        assert_eq!(
            one_opt_i64(&db, &format!("SELECT cron_next('0 0 * * 7', {MONDAY})"))?,
            Some(ts(2024, 1, 7, 0, 0))
        );
        // Both dom and dow restricted: whichever comes first, the 15th or a Monday.
        assert_eq!(
            one_opt_i64(&db, &format!("SELECT cron_next('0 0 15 * 1', {MONDAY})"))?,
            Some(ts(2024, 1, 8, 0, 0))
        );
        Ok(())
    }

    #[test]
    fn describe_and_expand() -> rusqlite::Result<()> {
        let db = db()?;
        assert_eq!(
            one_opt_text(&db, "SELECT cron_describe('*/15 9-17 * * 1-5')")?.as_deref(),
            Some("At minute 0,15,30,45 past hour 9-17 on Monday-Friday")
        );
        assert_eq!(
            one_opt_text(&db, "SELECT cron_describe('0 0 1 1 *')")?.as_deref(),
            Some("At 00:00 on day-of-month 1 in January")
        );
        assert_eq!(
            one_opt_text(&db, "SELECT cron_describe('* * * * *')")?.as_deref(),
            Some("Every minute")
        );
        assert_eq!(one_opt_text(&db, "SELECT cron_describe('bad')")?, None);
        assert_eq!(
            one_opt_text(&db, "SELECT cron_expand('*/15 9-17 * * 1-5', 'minute')")?.as_deref(),
            Some("0,15,30,45")
        );
        assert_eq!(
            one_opt_text(&db, "SELECT cron_expand('*/15 9-17 * * 1-5', 'DOW')")?.as_deref(),
            Some("1,2,3,4,5")
        );
        assert_eq!(
            one_opt_text(&db, "SELECT cron_expand('60 0 * * *', 'minute')")?,
            None
        );
        assert_eq!(
            one_opt_text(&db, "SELECT cron_expand('* * * * *', 'fortnight')")?,
            None
        );
        Ok(())
    }

    #[test]
    fn matches_day_ignores_time() -> rusqlite::Result<()> {
        let db = db()?;
        let afternoon = ts(2024, 1, 15, 13, 45);
        assert_eq!(
            one_i64(
                &db,
                &format!("SELECT cron_matches_day('0 0 15 * *', {afternoon})")
            )?,
            1
        );
        assert_eq!(
            one_i64(
                &db,
                &format!("SELECT cron_matches_day('0 0 16 * *', {afternoon})")
            )?,
            0
        );
        // The month field is honoured too.
        assert_eq!(
            one_i64(
                &db,
                &format!("SELECT cron_matches_day('0 0 15 2 *', {afternoon})")
            )?,
            0
        );
        assert_eq!(one_i64(&db, "SELECT cron_matches_day('bad', 0)")?, 0);
        Ok(())
    }

    #[test]
    fn sequences() -> rusqlite::Result<()> {
        let db = db()?;
        let next_three = format!(
            "{}|{}|{}",
            MONDAY + 86_400,
            MONDAY + 2 * 86_400,
            MONDAY + 3 * 86_400
        );
        assert_eq!(
            one_opt_text(
                &db,
                &format!("SELECT cron_next_n('0 0 * * *', {MONDAY}, 3)")
            )?
            .as_deref(),
            Some(next_three.as_str())
        );
        let prev_two = format!("{}|{}", MONDAY - 86_400, MONDAY - 2 * 86_400);
        assert_eq!(
            one_opt_text(
                &db,
                &format!("SELECT cron_prev_n('0 0 * * *', {MONDAY}, 2)")
            )?
            .as_deref(),
            Some(prev_two.as_str())
        );
        // Zero (or negative) count yields an empty string.
        assert_eq!(
            one_opt_text(
                &db,
                &format!("SELECT cron_next_n('* * * * *', {MONDAY}, 0)")
            )?
            .as_deref(),
            Some("")
        );
        // No match at all -> NULL.
        assert_eq!(
            one_opt_text(
                &db,
                &format!("SELECT cron_next_n('0 0 31 2 *', {MONDAY}, 3)")
            )?,
            None
        );
        assert_eq!(one_opt_text(&db, "SELECT cron_next_n('bad', 0, 3)")?, None);
        Ok(())
    }

    #[test]
    fn extreme_timestamps_do_not_panic() -> rusqlite::Result<()> {
        let db = db()?;
        // from + 1 overflows -> NULL instead of a panic.
        assert_eq!(
            one_opt_i64(&db, "SELECT cron_next('* * * * *', 9223372036854775807)")?,
            None
        );
        // from - 1 underflows -> NULL.
        assert_eq!(
            one_opt_i64(
                &db,
                "SELECT cron_prev('* * * * *', (-9223372036854775807 - 1))"
            )?,
            None
        );
        // Negative timestamps are ordinary instants before 1970.
        assert_eq!(one_i64(&db, "SELECT cron_matches('* * * * *', -1)")?, 1);
        assert_eq!(
            one_opt_i64(&db, "SELECT cron_next('* * * * *', -61)")?,
            Some(-60)
        );
        assert_eq!(
            one_opt_i64(&db, "SELECT cron_prev('* * * * *', 0)")?,
            Some(-60)
        );
        // Beyond chrono's calendar range -> NULL, not a panic.
        assert_eq!(
            one_opt_i64(&db, "SELECT cron_next('* * * * *', 9000000000000000)")?,
            None
        );
        Ok(())
    }

    #[test]
    fn malformed_expressions_are_rejected() -> rusqlite::Result<()> {
        let db = db()?;
        for expr in [
            "",
            " ",
            "* * * *",
            "* * * * * *",
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "* * 32 * *",
            "* * * 0 *",
            "* * * 13 *",
            "* * * * 8",
            "*/0 * * * *",
            "1/0 * * * *",
            "0-59/0 * * * *",
            "5-1 * * * *",
            "1,,2 * * * *",
            "-1 * * * *",
            "1- * * * *",
            "1-2-3 * * * *",
            "*/5/2 * * * *",
            "abc * * * *",
            "99999999999999999999 * * * *",
        ] {
            assert_eq!(
                one_i64(&db, &format!("SELECT cron_valid('{expr}')"))?,
                0,
                "{expr:?}"
            );
            assert_eq!(
                one_i64(&db, &format!("SELECT cron_matches('{expr}', 0)"))?,
                0,
                "{expr:?}"
            );
            assert_eq!(
                one_opt_text(&db, &format!("SELECT cron_fields('{expr}')"))?,
                None,
                "{expr:?}"
            );
            assert_eq!(
                one_opt_i64(&db, &format!("SELECT cron_next('{expr}', 0)"))?,
                None,
                "{expr:?}"
            );
            assert_eq!(
                one_opt_i64(&db, &format!("SELECT cron_prev('{expr}', 0)"))?,
                None,
                "{expr:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn weekday_zero_and_seven_agree() -> rusqlite::Result<()> {
        let db = db()?;
        let sunday = ts(2024, 1, 7, 12, 30);
        assert_eq!(
            one_i64(
                &db,
                &format!("SELECT cron_matches('30 12 * * 7', {sunday})")
            )?,
            1
        );
        assert_eq!(
            one_i64(
                &db,
                &format!("SELECT cron_matches('30 12 * * 0', {sunday})")
            )?,
            1
        );
        assert_eq!(
            one_i64(
                &db,
                &format!("SELECT cron_matches('30 12 * * 1', {sunday})")
            )?,
            0
        );
        assert_eq!(
            one_opt_i64(&db, &format!("SELECT cron_next('0 0 * * 7', {MONDAY})"))?,
            one_opt_i64(&db, &format!("SELECT cron_next('0 0 * * 0', {MONDAY})"))?
        );
        Ok(())
    }

    #[test]
    fn month_ends_and_leap_years() -> rusqlite::Result<()> {
        let db = db()?;
        // The 31st does not exist in February 2023, so the next one is in March.
        assert_eq!(
            one_opt_i64(
                &db,
                &format!("SELECT cron_next('0 0 31 * *', {})", ts(2023, 2, 1, 0, 0))
            )?,
            Some(ts(2023, 3, 31, 0, 0))
        );
        assert_eq!(
            one_opt_i64(
                &db,
                &format!("SELECT cron_prev('0 0 31 * *', {})", ts(2023, 3, 1, 0, 0))
            )?,
            Some(ts(2023, 1, 31, 0, 0))
        );
        // 29 February only in leap years; 30 February never.
        assert_eq!(
            one_opt_i64(
                &db,
                &format!("SELECT cron_next('0 0 29 2 *', {})", ts(2023, 3, 1, 0, 0))
            )?,
            Some(ts(2024, 2, 29, 0, 0))
        );
        assert_eq!(
            one_i64(
                &db,
                &format!(
                    "SELECT cron_matches('0 0 29 2 *', {})",
                    ts(2024, 2, 29, 0, 0)
                )
            )?,
            1
        );
        assert_eq!(
            one_i64(
                &db,
                &format!(
                    "SELECT cron_matches('0 0 29 2 *', {})",
                    ts(2023, 2, 28, 0, 0)
                )
            )?,
            0
        );
        assert_eq!(
            one_opt_i64(
                &db,
                &format!("SELECT cron_next('0 0 30 2 *', {})", ts(2023, 1, 1, 0, 0))
            )?,
            None
        );
        Ok(())
    }

    #[test]
    fn seconds_are_ignored() -> rusqlite::Result<()> {
        let db = db()?;
        let base = ts(2024, 6, 10, 9, 15);
        for offset in [0, 1, 30, 59] {
            assert_eq!(
                one_i64(
                    &db,
                    &format!("SELECT cron_matches('15 9 * * *', {})", base + offset)
                )?,
                1
            );
            assert_eq!(
                one_i64(
                    &db,
                    &format!("SELECT cron_matches_day('15 9 * * *', {})", base + offset)
                )?,
                1
            );
        }
        assert_eq!(
            one_i64(&db, &format!("SELECT cron_matches('14 9 * * *', {base})"))?,
            0
        );
        Ok(())
    }

    #[test]
    fn sequence_limits() -> rusqlite::Result<()> {
        let db = db()?;
        // n above MAX_SEQUENCE is clamped to 1000 entries.
        let text = one_opt_text(
            &db,
            &format!("SELECT cron_next_n('* * * * *', {MONDAY}, 5000)"),
        )?
        .unwrap();
        assert_eq!(text.split('|').count(), 1000);
        // Non-positive n yields an empty string.
        assert_eq!(
            one_opt_text(
                &db,
                &format!("SELECT cron_next_n('* * * * *', {MONDAY}, -5)")
            )?
            .as_deref(),
            Some("")
        );
        assert_eq!(
            one_opt_text(
                &db,
                &format!("SELECT cron_prev_n('* * * * *', {MONDAY}, 0)")
            )?
            .as_deref(),
            Some("")
        );
        Ok(())
    }

    #[test]
    fn integer_edges() -> rusqlite::Result<()> {
        let db = db()?;
        let max = "9223372036854775807";
        let min = "(-9223372036854775807 - 1)";
        // Timestamps outside chrono's calendar range simply fail to match.
        assert_eq!(
            one_i64(&db, &format!("SELECT cron_matches('* * * * *', {max})"))?,
            0
        );
        assert_eq!(
            one_i64(&db, &format!("SELECT cron_matches('* * * * *', {min})"))?,
            0
        );
        assert_eq!(
            one_i64(&db, &format!("SELECT cron_matches_day('* * * * *', {max})"))?,
            0
        );
        assert_eq!(
            one_opt_i64(&db, &format!("SELECT cron_next('* * * * *', {max})"))?,
            None
        );
        assert_eq!(
            one_opt_i64(&db, &format!("SELECT cron_prev('* * * * *', {min})"))?,
            None
        );
        assert_eq!(
            one_opt_text(&db, &format!("SELECT cron_next_n('* * * * *', {max}, 3)"))?,
            None
        );
        assert_eq!(
            one_opt_i64(&db, &format!("SELECT cron_next_day('* * * * *', {max})"))?,
            None
        );
        Ok(())
    }

    #[test]
    fn next_day_function() -> rusqlite::Result<()> {
        let db = db()?;
        // Strictly after the date, so midnight of a matching day moves on.
        assert_eq!(
            one_opt_i64(
                &db,
                &format!(
                    "SELECT cron_next_day('0 0 1 1 *', {})",
                    ts(2024, 12, 31, 23, 59)
                )
            )?,
            Some(ts(2025, 1, 1, 0, 0))
        );
        assert_eq!(
            one_opt_i64(&db, &format!("SELECT cron_next_day('0 0 * * 1', {MONDAY})"))?,
            Some(ts(2024, 1, 8, 0, 0))
        );
        // Mid-day on a matching date still moves to the next matching date.
        assert_eq!(
            one_opt_i64(
                &db,
                &format!(
                    "SELECT cron_next_day('0 0 15 * *', {})",
                    ts(2024, 1, 15, 12, 0)
                )
            )?,
            Some(ts(2024, 2, 15, 0, 0))
        );
        // Time-of-day fields do not matter.
        assert_eq!(
            one_opt_i64(
                &db,
                &format!(
                    "SELECT cron_next_day('23 59 29 2 *', {})",
                    ts(2024, 3, 1, 0, 0)
                )
            )?,
            Some(ts(2028, 2, 29, 0, 0))
        );
        // dom/dow OR rule applies to the day check.
        assert_eq!(
            one_opt_i64(
                &db,
                &format!("SELECT cron_next_day('0 0 15 * 1', {MONDAY})")
            )?,
            Some(ts(2024, 1, 8, 0, 0))
        );
        assert_eq!(
            one_opt_i64(
                &db,
                &format!("SELECT cron_next_day('0 0 31 2 *', {MONDAY})")
            )?,
            None
        );
        assert_eq!(one_opt_i64(&db, "SELECT cron_next_day('bad', 0)")?, None);
        Ok(())
    }
}

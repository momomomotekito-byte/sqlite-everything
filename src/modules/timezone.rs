//! Fixed-offset timezone helpers.
//!
//! Every function works with an offset in minutes from UTC (for example
//! `+09:00` is 540 minutes). Daylight saving time is deliberately not
//! handled: only fixed offsets are supported, so callers must pass the
//! offset that is actually in effect at the instant they want to format.
//!
//! Plausible civil offsets span `-12:00..=+14:00` (see `offset_is_valid`).
//! Offsets are accepted as integer minutes or as text (`+09:00`, `-0530`,
//! `+9`, `Z`, `UTC`), and unix timestamps accept integer, real and
//! numeric-text arguments.

use crate::util::{err, flags, int, s};
use chrono::{DateTime, Datelike, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, Timelike};
use rusqlite::{functions::Context, Result};
use std::cmp::Ordering;

/// Smallest plausible civil offset: UTC-12:00.
const MIN_OFFSET_MINUTES: i64 = -12 * 60;
/// Largest plausible civil offset: UTC+14:00.
const MAX_OFFSET_MINUTES: i64 = 14 * 60;
/// `chrono::FixedOffset` only represents offsets strictly inside one day.
const CHRONO_OFFSET_LIMIT_MINUTES: i64 = 24 * 60;

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("offset_parse", 1, flags(), |ctx| {
        Ok(offset_parse(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("offset_format", 1, flags(), |ctx| {
        Ok(offset_format(offset_arg(ctx, 0)?))
    })?;
    db.create_scalar_function("format_in_offset", 3, flags(), |ctx| {
        Ok(format_in_offset(
            ts_arg(ctx, 0)?,
            offset_arg(ctx, 1)?,
            &s(ctx, 2)?,
        ))
    })?;
    db.create_scalar_function("date_in_offset", 2, flags(), |ctx| {
        Ok(date_in_offset(ts_arg(ctx, 0)?, offset_arg(ctx, 1)?))
    })?;
    db.create_scalar_function("time_in_offset", 2, flags(), |ctx| {
        Ok(time_in_offset(ts_arg(ctx, 0)?, offset_arg(ctx, 1)?))
    })?;
    db.create_scalar_function("convert_offset", 3, flags(), |ctx| {
        Ok(convert_offset(
            ts_arg(ctx, 0)?,
            offset_arg(ctx, 1)?,
            offset_arg(ctx, 2)?,
        ))
    })?;
    db.create_scalar_function("offset_hours", 1, flags(), |ctx| {
        Ok(offset_hours(offset_arg(ctx, 0)?))
    })?;
    db.create_scalar_function("offset_from_name", 1, flags(), |ctx| {
        Ok(offset_from_name(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("offset_add", 2, flags(), |ctx| {
        Ok(offset_add(offset_arg(ctx, 0)?, offset_arg(ctx, 1)?))
    })?;
    db.create_scalar_function("offset_diff", 2, flags(), |ctx| {
        Ok(offset_diff(offset_arg(ctx, 0)?, offset_arg(ctx, 1)?))
    })?;
    db.create_scalar_function("offset_is_valid", 1, flags(), |ctx| {
        Ok(offset_is_valid(offset_arg(ctx, 0)?))
    })?;
    db.create_scalar_function("format_rfc3339_offset", 3, flags(), |ctx| {
        Ok(format_rfc3339_offset(
            ts_arg(ctx, 0)?,
            offset_arg(ctx, 1)?,
            int(ctx, 2)?,
        ))
    })?;
    Ok(())
}

/// Parses an UTC offset such as `+09:00`, `-0530`, `+9`, `Z` or `UTC` into
/// minutes.
///
/// Accepted spellings, after trimming surrounding whitespace:
/// `Z`/`UTC` (any ASCII case), an optional `+`/`-` sign, then either
/// `H`..`HH`, `HMM`..`HHMM`, or `H:MM`..`HH:MM` with one or two digits per
/// component. The sign defaults to `+`.
///
/// Returns `None` (SQL NULL) when the text is malformed or outside the
/// plausible civil range `-12:00..=+14:00` (see [`offset_is_valid`]).
pub fn offset_parse(text: &str) -> Option<i64> {
    // Work on bytes: the grammar is pure ASCII, so no UTF-8 decoding is
    // needed beyond the `trim` that keeps the documented semantics.
    let bytes = text.trim().as_bytes();

    // Fast paths for the two zero spellings, in any ASCII case.
    match bytes {
        [z] if z.eq_ignore_ascii_case(&b'z') => return Some(0),
        [u, t, c]
            if u.eq_ignore_ascii_case(&b'u')
                && t.eq_ignore_ascii_case(&b't')
                && c.eq_ignore_ascii_case(&b'c') =>
        {
            return Some(0)
        }
        _ => {}
    }

    // Fast path for the canonical `±HH:MM` spelling, the most common one.
    // Anything of that exact shape is decided here: without a sign the
    // hour component would be three digits, which the general parser
    // rejects as well.
    if bytes.len() == 6 && bytes[3] == b':' {
        let sign = match bytes[0] {
            b'+' => 1i64,
            b'-' => -1i64,
            _ => return None,
        };
        let (h1, h2, m1, m2) = (bytes[1], bytes[2], bytes[4], bytes[5]);
        if !(h1.is_ascii_digit()
            && h2.is_ascii_digit()
            && m1.is_ascii_digit()
            && m2.is_ascii_digit())
        {
            return None;
        }
        let hours = i64::from(h1 - b'0') * 10 + i64::from(h2 - b'0');
        let minutes = i64::from(m1 - b'0') * 10 + i64::from(m2 - b'0');
        let total = sign * (hours * 60 + minutes);
        return if minutes <= 59 && offset_is_valid(total) {
            Some(total)
        } else {
            None
        };
    }

    let (sign, rest) = match bytes.first() {
        Some(b'+') => (1i64, &bytes[1..]),
        Some(b'-') => (-1i64, &bytes[1..]),
        Some(_) => (1i64, bytes),
        None => return None,
    };

    let (hours, minutes) = match rest.iter().position(|&b| b == b':') {
        // Colon form: `H:MM` .. `HH:MM` (one or two digits per component).
        Some(colon) => (
            component(&rest[..colon], 2)?,
            component(&rest[colon + 1..], 2)?,
        ),
        // Compact form: `H`, `HH`, `HMM` or `HHMM`.
        None => {
            let value = component(rest, 4)?;
            if rest.len() > 2 {
                (value / 100, value % 100)
            } else {
                (value, 0)
            }
        }
    };
    if minutes > 59 {
        return None;
    }
    let total = sign * (hours * 60 + minutes);
    if offset_is_valid(total) {
        Some(total)
    } else {
        None
    }
}

/// One numeric offset component: non-empty, at most `max_digits` ASCII
/// digits, accumulated without going through the generic `str::parse`.
#[inline]
fn component(bytes: &[u8], max_digits: usize) -> Option<i64> {
    if bytes.is_empty() || bytes.len() > max_digits {
        return None;
    }
    let mut value = 0i64;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        value = value * 10 + (b - b'0') as i64;
    }
    Some(value)
}

/// Formats minutes as a signed `+HH:MM` offset, e.g. `540` -> `+09:00`.
///
/// This is a pure formatter: it does not range-check its argument, so
/// `offset_format(1500)` is `+25:00`. Use [`offset_is_valid`] to test
/// whether an offset is plausible.
pub fn offset_format(minutes: i64) -> String {
    let sign = if minutes < 0 { '-' } else { '+' };
    let abs = minutes.unsigned_abs();
    let hours = abs / 60;
    let mins = abs % 60;

    // "+HH:MM" with at least two hour digits; i64::MIN is the longest case
    // at 22 bytes. Digits are rendered by hand to avoid the format machinery.
    let mut out = String::with_capacity(22);
    out.push(sign);
    let mut digits = [0u8; 20];
    let mut start = digits.len();
    let mut h = hours;
    loop {
        start -= 1;
        digits[start] = b'0' + (h % 10) as u8;
        h /= 10;
        if h == 0 {
            break;
        }
    }
    // Hours are zero-padded to at least two digits, like `{:02}`.
    while digits.len() - start < 2 {
        start -= 1;
        digits[start] = b'0';
    }
    for &d in &digits[start..] {
        out.push(d as char);
    }
    out.push(':');
    out.push((b'0' + (mins / 10) as u8) as char);
    out.push((b'0' + (mins % 10) as u8) as char);
    out
}

/// Formats a unix timestamp in a fixed offset using a chrono format string.
/// Returns an empty string when the timestamp is out of range, the offset is
/// impossible for chrono (24 hours or more), or the format string is invalid.
pub fn format_in_offset(ts: i64, offset: i64, fmt: &str) -> String {
    let dt = match DateTime::from_timestamp(ts, 0) {
        Some(dt) => dt,
        None => return String::new(),
    };
    let tz = match fixed_offset(offset) {
        Some(tz) => tz,
        None => return String::new(),
    };
    // Attaching the offset as a timezone is equivalent to shifting the
    // timestamp by it, and keeps `%z`/`%:z`/`%Z` specifiers correct.
    let local = dt.with_timezone(&tz);
    let mut out = String::new();
    // `write!` reports invalid format specifiers as an error instead of
    // panicking the way `to_string()` would.
    use std::fmt::Write as _;
    match write!(out, "{}", local.format(fmt)) {
        Ok(()) => out,
        Err(_) => String::new(),
    }
}

/// A chrono fixed offset for a minutes value, or `None` when out of range.
///
/// The range check keeps the multiplication below exact and makes the
/// `i32` conversion lossless, so only one `FixedOffset` is ever built.
fn fixed_offset(minutes: i64) -> Option<FixedOffset> {
    if minutes <= -CHRONO_OFFSET_LIMIT_MINUTES || minutes >= CHRONO_OFFSET_LIMIT_MINUTES {
        return None;
    }
    FixedOffset::east_opt((minutes * 60) as i32)
}

/// The local naive datetime of `ts` at `offset`, or `None` when the
/// timestamp or offset is out of range, or when applying the offset would
/// overflow chrono's datetime range at its extreme edge.
fn local_naive(ts: i64, offset: i64) -> Option<NaiveDateTime> {
    let utc = DateTime::from_timestamp(ts, 0)?.naive_utc();
    utc.checked_add_offset(fixed_offset(offset)?)
}

/// `YYYY-MM-DD` for a unix timestamp in a fixed offset.
pub fn date_in_offset(ts: i64, offset: i64) -> String {
    match local_naive(ts, offset) {
        Some(dt) => {
            let mut out = String::with_capacity(10);
            push_date(&mut out, dt.date());
            out
        }
        // Invalid input renders as "", and the range edge keeps chrono's
        // overflowing rendering instead of losing the value.
        None => format_in_offset(ts, offset, "%Y-%m-%d"),
    }
}

/// `HH:MM:SS` for a unix timestamp in a fixed offset.
pub fn time_in_offset(ts: i64, offset: i64) -> String {
    match local_naive(ts, offset) {
        Some(dt) => {
            let mut out = String::with_capacity(8);
            push_time(&mut out, dt.time());
            out
        }
        None => format_in_offset(ts, offset, "%H:%M:%S"),
    }
}

/// Appends `value` as decimal digits, zero-padded to at least `width`.
#[inline]
fn push_number(out: &mut String, value: u32, width: usize) {
    let mut buf = [0u8; 10];
    let mut start = buf.len();
    let mut v = value;
    loop {
        start -= 1;
        buf[start] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    while buf.len() - start < width {
        start -= 1;
        buf[start] = b'0';
    }
    for &b in &buf[start..] {
        out.push(b as char);
    }
}

/// Appends `YYYY-MM-DD`, exactly matching chrono's `%Y-%m-%d` (chrono
/// prints an explicit sign for years outside `0..=9999`).
fn push_date(out: &mut String, date: NaiveDate) {
    let year = date.year();
    if (0..10_000).contains(&year) {
        push_number(out, year as u32, 4);
    } else {
        out.push(if year < 0 { '-' } else { '+' });
        push_number(out, year.unsigned_abs(), 4);
    }
    out.push('-');
    push_number(out, date.month(), 2);
    out.push('-');
    push_number(out, date.day(), 2);
}

/// Appends `HH:MM:SS`, exactly matching chrono's `%H:%M:%S`.
fn push_time(out: &mut String, time: NaiveTime) {
    push_number(out, time.hour(), 2);
    out.push(':');
    push_number(out, time.minute(), 2);
    out.push(':');
    push_number(out, time.second(), 2);
}

/// Converts a unix timestamp between two fixed offsets.
///
/// A unix timestamp is an absolute instant, so changing the display offset
/// does not change its numeric value: the same moment is simply rendered
/// differently (see `format_in_offset`). This function therefore returns
/// `ts` unchanged; it exists so SQL can spell the conversion out and pair it
/// with the formatting helpers. The two offsets are accepted (and type
/// checked) for symmetry with those helpers but cannot affect the result.
pub fn convert_offset(ts: i64, from_offset: i64, to_offset: i64) -> i64 {
    // Offsets only affect presentation; the instant itself is offset-free.
    let _ = (from_offset, to_offset);
    ts
}

/// Offset in minutes as fractional hours, e.g. `330` -> `5.5`.
pub fn offset_hours(minutes: i64) -> f64 {
    minutes as f64 / 60.0
}

/// Whether an offset in minutes is a plausible civil offset,
/// i.e. within `-12:00..=+14:00`.
pub fn offset_is_valid(minutes: i64) -> bool {
    (MIN_OFFSET_MINUTES..=MAX_OFFSET_MINUTES).contains(&minutes)
}

/// Adds two offsets in minutes, returning `None` on `i64` overflow.
pub fn offset_add(a: i64, b: i64) -> Option<i64> {
    a.checked_add(b)
}

/// Difference `a - b` between two offsets in minutes, `None` on overflow.
pub fn offset_diff(a: i64, b: i64) -> Option<i64> {
    a.checked_sub(b)
}

/// Fixed-offset abbreviations sorted by their ASCII-lowercase name, so
/// [`offset_from_name`] can binary-search the table.
const NAMED_OFFSETS: [(&str, i64); 38] = [
    ("acst", 570),
    ("aest", 600),
    ("akst", -540),
    ("art", -180),
    ("ast", -240),
    ("awst", 480),
    ("brt", -180),
    ("cet", 60),
    ("clt", -240),
    ("cot", -300),
    ("cst", -360),
    ("eat", 180),
    ("eet", 120),
    ("est", -300),
    ("gmt", 0),
    ("gst", 240),
    ("hkt", 480),
    ("hst", -600),
    ("ist", 330),
    ("jst", 540),
    ("kst", 540),
    ("msk", 180),
    ("mst", -420),
    ("npt", 345),
    ("nst", -210),
    ("nzst", 720),
    ("pet", -300),
    ("pkt", 300),
    ("pst", -480),
    ("sast", 120),
    ("sgt", 480),
    ("ut", 0),
    ("utc", 0),
    ("uyt", -180),
    ("vet", -240),
    ("wat", 60),
    ("wet", 0),
    ("z", 0),
];

/// Resolves a common fixed-offset abbreviation (UTC, GMT, JST, EST, PST,
/// CET, ...) to minutes. Case-insensitive; `None` for unknown names.
///
/// The table is deliberately made of *standard* offsets only: DST variants
/// (EDT, CEST, ...) are not listed because this module never applies DST
/// rules. `IST` is ambiguous and resolves to the Indian standard time
/// (+05:30).
pub fn offset_from_name(name: &str) -> Option<i64> {
    let name = name.trim();
    // Case-insensitive binary search over the sorted table.
    let mut lo = 0usize;
    let mut hi = NAMED_OFFSETS.len();
    while lo < hi {
        let mid = (lo + hi) / 2;
        let (candidate, minutes) = NAMED_OFFSETS[mid];
        match candidate
            .bytes()
            .cmp(name.bytes().map(|b| b.to_ascii_lowercase()))
        {
            Ordering::Less => lo = mid + 1,
            Ordering::Greater => hi = mid,
            Ordering::Equal => return Some(minutes),
        }
    }
    None
}

/// RFC 3339 rendering of a unix timestamp in a fixed offset, e.g.
/// `2023-11-15T07:13:20.000+09:00` for `(1700000000, 540, 3)`.
///
/// `frac_digits` is clamped to `0..=9`; the timestamp itself has second
/// resolution, so the fractional part is always zeros but the width is
/// preserved for consumers that expect a fixed number of digits.
/// Returns an empty string in the same cases as [`format_in_offset`].
pub fn format_rfc3339_offset(ts: i64, offset: i64, frac_digits: i64) -> String {
    let mut out = match local_naive(ts, offset) {
        Some(dt) => {
            let mut out = String::with_capacity(35);
            push_date(&mut out, dt.date());
            out.push('T');
            push_time(&mut out, dt.time());
            out
        }
        // Invalid input renders as "", and the range edge keeps chrono's
        // overflowing rendering instead of losing the value.
        None => format_in_offset(ts, offset, "%Y-%m-%dT%H:%M:%S"),
    };
    if out.is_empty() {
        return out;
    }
    let digits = frac_digits.clamp(0, 9) as usize;
    if digits > 0 {
        out.push('.');
        for _ in 0..digits {
            out.push('0');
        }
    }
    out.push_str(&offset_format(offset));
    out
}

/// Reads a unix timestamp argument: INTEGER, REAL (truncated towards zero)
/// or numeric text. Errors for NULL, blobs and non-numeric text.
fn ts_arg(ctx: &Context<'_>, i: usize) -> Result<i64> {
    if let Ok(Some(v)) = ctx.get::<Option<i64>>(i) {
        return Ok(v);
    }
    if let Ok(Some(v)) = ctx.get::<Option<f64>>(i) {
        return if v.is_finite() {
            Ok(v.trunc() as i64)
        } else {
            Err(err("timestamp is not a finite number"))
        };
    }
    if let Ok(Some(text)) = ctx.get::<Option<String>>(i) {
        let text = text.trim();
        if let Ok(v) = text.parse::<i64>() {
            return Ok(v);
        }
        if let Ok(v) = text.parse::<f64>() {
            if v.is_finite() {
                return Ok(v.trunc() as i64);
            }
        }
    }
    Err(err("expected a numeric unix timestamp"))
}

/// Reads an offset argument: INTEGER/REAL minutes, or text in any form
/// accepted by [`offset_parse`] (`+09:00`, `-0530`, `Z`, `UTC`, ...).
fn offset_arg(ctx: &Context<'_>, i: usize) -> Result<i64> {
    if let Ok(Some(v)) = ctx.get::<Option<i64>>(i) {
        return Ok(v);
    }
    if let Ok(Some(v)) = ctx.get::<Option<f64>>(i) {
        return if v.is_finite() {
            Ok(v.round() as i64)
        } else {
            Err(err("offset is not a finite number"))
        };
    }
    if let Ok(Some(text)) = ctx.get::<Option<String>>(i) {
        return offset_parse(&text).ok_or_else(|| err("invalid UTC offset text"));
    }
    Err(err("expected an integer or text UTC offset"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn db() -> rusqlite::Result<Connection> {
        let conn = Connection::open_in_memory()?;
        register(&conn)?;
        Ok(conn)
    }

    #[test]
    fn offset_parse_accepts_common_forms() -> rusqlite::Result<()> {
        let conn = db()?;
        let parse = |text: &str| -> rusqlite::Result<Option<i64>> {
            conn.query_row("select offset_parse(?1)", [text], |row| row.get(0))
        };
        assert_eq!(parse("+09:00")?, Some(540));
        assert_eq!(parse("-0530")?, Some(-330));
        assert_eq!(parse("+9")?, Some(540));
        assert_eq!(parse("09:00")?, Some(540));
        assert_eq!(parse("Z")?, Some(0));
        assert_eq!(parse("UTC")?, Some(0));
        assert_eq!(parse(" utc ")?, Some(0));
        Ok(())
    }

    #[test]
    fn offset_parse_rejects_garbage() -> rusqlite::Result<()> {
        let conn = db()?;
        let parse = |text: &str| -> rusqlite::Result<Option<i64>> {
            conn.query_row("select offset_parse(?1)", [text], |row| row.get(0))
        };
        assert_eq!(parse("")?, None);
        assert_eq!(parse("nope")?, None);
        assert_eq!(parse("+24:00")?, None);
        assert_eq!(parse("+09:60")?, None);
        assert_eq!(parse("+09:00:00")?, None);
        // Outside the plausible civil range -12:00..=+14:00.
        assert_eq!(parse("+14:01")?, None);
        assert_eq!(parse("-12:01")?, None);
        assert_eq!(parse("-13:00")?, None);
        Ok(())
    }

    #[test]
    fn offset_parse_accepts_civil_range_edges() {
        assert_eq!(offset_parse("+14:00"), Some(840));
        assert_eq!(offset_parse("-12:00"), Some(-720));
        assert_eq!(offset_parse("+13:59"), Some(839));
    }

    #[test]
    fn offset_parse_handles_edges_and_alt_spellings() {
        // Sign is optional; compact forms split the last two digits as minutes.
        assert_eq!(offset_parse("9"), Some(540));
        assert_eq!(offset_parse("-9"), Some(-540));
        assert_eq!(offset_parse("530"), Some(330));
        assert_eq!(offset_parse("+0530"), Some(330));
        assert_eq!(offset_parse("5:30"), Some(330));
        assert_eq!(offset_parse("-0:30"), Some(-30));
        assert_eq!(offset_parse("-00:30"), Some(-30));
        assert_eq!(offset_parse("-00:00"), Some(0));
        // `Z` / `UTC` in any ASCII case, with surrounding whitespace.
        for text in ["z", "Z", "utc", "UTC", "Utc", "  z  ", "\tutc\n"] {
            assert_eq!(offset_parse(text), Some(0), "{text:?}");
        }
        // Malformed spellings.
        for text in [
            "",
            "+",
            "-",
            ":",
            "+:",
            "+09:",
            ":30",
            "1:234",
            "+12345",
            "+09:00:00",
            "+9 0",
            "UTC+9",
            "GMT",
            "nope",
            "＋09:00",
        ] {
            assert_eq!(offset_parse(text), None, "{text:?}");
        }
        // Range edges and impossible components.
        assert_eq!(offset_parse("+14:00"), Some(840));
        assert_eq!(offset_parse("-12:00"), Some(-720));
        assert_eq!(offset_parse("+14:01"), None);
        assert_eq!(offset_parse("-12:01"), None);
        assert_eq!(offset_parse("+99:00"), None);
        assert_eq!(offset_parse("+09:60"), None);
    }

    #[test]
    fn offset_format_pads_and_signs() -> rusqlite::Result<()> {
        let conn = db()?;
        let fmt = |minutes: i64| -> rusqlite::Result<String> {
            conn.query_row("select offset_format(?1)", [minutes], |row| row.get(0))
        };
        assert_eq!(fmt(540)?, "+09:00");
        assert_eq!(fmt(-330)?, "-05:30");
        assert_eq!(fmt(0)?, "+00:00");
        assert_eq!(fmt(-1)?, "-00:01");
        // The extreme i64 value is formatted without overflow.
        assert_eq!(fmt(i64::MIN)?, "-153722867280912930:08");
        Ok(())
    }

    #[test]
    fn offset_format_accepts_text() -> rusqlite::Result<()> {
        let conn = db()?;
        let out: String = conn.query_row("select offset_format('+05:30')", [], |row| row.get(0))?;
        assert_eq!(out, "+05:30");
        Ok(())
    }

    #[test]
    fn date_and_time_follow_the_offset() -> rusqlite::Result<()> {
        let conn = db()?;
        // 1700000000 is 2023-11-14T22:13:20Z.
        let (date, time): (String, String) = conn.query_row(
            "select date_in_offset(1700000000, 540), time_in_offset(1700000000, 540)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(date, "2023-11-15");
        assert_eq!(time, "07:13:20");
        Ok(())
    }

    #[test]
    fn format_in_offset_supports_custom_patterns() -> rusqlite::Result<()> {
        let conn = db()?;
        let out: String = conn.query_row(
            "select format_in_offset(1700000000, -330, '%Y-%m-%d %H:%M:%S')",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(out, "2023-11-14 16:43:20");
        // %z is the compact form and %:z the colon form of the same offset.
        let z: String = conn.query_row(
            "select format_in_offset(1700000000, 540, '%z %:z')",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(z, "+0900 +09:00");
        let bad: String =
            conn.query_row("select format_in_offset(0, 0, '%Q')", [], |row| row.get(0))?;
        assert_eq!(bad, "");
        Ok(())
    }

    #[test]
    fn sql_arguments_accept_text_offsets_and_real_timestamps() -> rusqlite::Result<()> {
        let conn = db()?;
        // A REAL timestamp is truncated to whole seconds (1700000000.9).
        let time: String = conn.query_row(
            "select format_in_offset(1700000000.9, '+09:00', '%H:%M')",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(time, "07:13");
        // TEXT offsets work anywhere an offset is expected.
        let hours: f64 = conn.query_row("select offset_hours('+05:30')", [], |row| row.get(0))?;
        assert_eq!(hours, 5.5);
        // Numeric text timestamps are accepted too.
        let date: String = conn.query_row("select date_in_offset('1700000000', 0)", [], |row| {
            row.get(0)
        })?;
        assert_eq!(date, "2023-11-14");
        // Invalid offsets are an error, not a silent NULL.
        assert!(conn
            .query_row("select date_in_offset(0, 'nope')", [], |row| row
                .get::<_, String>(0))
            .is_err());
        Ok(())
    }

    #[test]
    fn convert_offset_keeps_the_instant() -> rusqlite::Result<()> {
        let conn = db()?;
        let ts: i64 =
            conn.query_row("select convert_offset(1700000000, 540, -330)", [], |row| {
                row.get(0)
            })?;
        assert_eq!(ts, 1700000000);
        // The offsets are type-checked even though they cannot change the result.
        assert!(conn
            .query_row("select convert_offset(0, 'nope', 0)", [], |row| row
                .get::<_, i64>(0))
            .is_err());
        Ok(())
    }

    #[test]
    fn offset_hours_is_fractional() -> rusqlite::Result<()> {
        let conn = db()?;
        let h: f64 = conn.query_row("select offset_hours(330)", [], |row| row.get(0))?;
        assert_eq!(h, 5.5);
        let neg: f64 = conn.query_row("select offset_hours(-90)", [], |row| row.get(0))?;
        assert_eq!(neg, -1.5);
        Ok(())
    }

    #[test]
    fn offset_from_name_knows_common_zones() {
        assert_eq!(offset_from_name("JST"), Some(540));
        assert_eq!(offset_from_name(" utc "), Some(0));
        assert_eq!(offset_from_name("EST"), Some(-300));
        assert_eq!(offset_from_name("cet"), Some(60));
        assert_eq!(offset_from_name("PST"), Some(-480));
        assert_eq!(offset_from_name("NOPE"), None);
        // IST is ambiguous; the table deliberately picks the Indian one.
        assert_eq!(offset_from_name("IST"), Some(330));
    }

    #[test]
    fn named_offset_table_is_sorted_and_searchable() {
        // The binary search relies on strict lexicographic order.
        assert!(NAMED_OFFSETS.windows(2).all(|w| w[0].0 < w[1].0));
        for &(name, minutes) in &NAMED_OFFSETS {
            assert_eq!(offset_from_name(name), Some(minutes), "{name}");
            assert_eq!(
                offset_from_name(&name.to_ascii_uppercase()),
                Some(minutes),
                "{name}"
            );
        }
        assert_eq!(offset_from_name(""), None);
        assert_eq!(offset_from_name("UTC!"), None);
        assert_eq!(offset_from_name("日本語"), None);
        assert_eq!(offset_from_name("jst "), Some(540));
    }

    #[test]
    fn offset_arithmetic_checks_overflow() {
        assert_eq!(offset_add(540, -330), Some(210));
        assert_eq!(offset_add(i64::MAX, 1), None);
        assert_eq!(offset_diff(540, -330), Some(870));
        assert_eq!(offset_diff(i64::MIN, 1), None);
        assert!(offset_is_valid(-720));
        assert!(offset_is_valid(840));
        assert!(!offset_is_valid(-721));
        assert!(!offset_is_valid(841));
    }

    #[test]
    fn rfc3339_formatting_adds_fraction_and_zone() -> rusqlite::Result<()> {
        let conn = db()?;
        let out: String = conn.query_row(
            "select format_rfc3339_offset(1700000000, 540, 3)",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(out, "2023-11-15T07:13:20.000+09:00");
        let no_frac: String = conn.query_row(
            "select format_rfc3339_offset(1700000000, -330, 0)",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(no_frac, "2023-11-14T16:43:20-05:30");
        // frac_digits is clamped to 0..=9.
        let clamped: String = conn.query_row(
            "select format_rfc3339_offset(1700000000, 0, 99)",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(clamped, "2023-11-14T22:13:20.000000000+00:00");
        Ok(())
    }

    #[test]
    fn format_helpers_handle_extremes() {
        // Timestamps outside chrono's representable range render as "".
        assert_eq!(format_in_offset(i64::MAX, 0, "%Y"), "");
        assert_eq!(format_in_offset(i64::MIN, 0, "%Y"), "");
        assert_eq!(date_in_offset(i64::MAX, 0), "");
        assert_eq!(time_in_offset(i64::MIN, 0), "");
        assert_eq!(format_rfc3339_offset(i64::MAX, 0, 3), "");
        // A whole day (or more) is not a representable chrono offset.
        assert_eq!(format_in_offset(0, 1440, "%Y"), "");
        assert_eq!(format_in_offset(0, -1440, "%Y"), "");
        assert_eq!(date_in_offset(0, i64::MAX), "");
        // One minute inside the limit still works.
        assert_eq!(date_in_offset(0, 1439), "1970-01-01");
        assert_eq!(date_in_offset(0, -1439), "1969-12-31");
        // Negative timestamps.
        assert_eq!(date_in_offset(-1, 0), "1969-12-31");
        assert_eq!(time_in_offset(-1, 0), "23:59:59");
        assert_eq!(date_in_offset(-1, 540), "1970-01-01");
        assert_eq!(time_in_offset(-1, 540), "08:59:59");
        // The very edge of chrono's range must not panic. With a zero
        // offset it renders normally; a nonzero offset overflows the naive
        // range, which chrono renders anyway, so the fast paths fall back
        // to it instead of dropping the value.
        let max = NaiveDateTime::MAX.and_utc().timestamp();
        let min = NaiveDateTime::MIN.and_utc().timestamp();
        assert_eq!(date_in_offset(max, 0), "+262142-12-31");
        assert_eq!(time_in_offset(min, 0), "00:00:00");
        for (ts, offset) in [(max, 60), (min, -60)] {
            let expected_date = format_in_offset(ts, offset, "%Y-%m-%d");
            let expected_time = format_in_offset(ts, offset, "%H:%M:%S");
            assert!(!expected_date.is_empty());
            assert_eq!(date_in_offset(ts, offset), expected_date);
            assert_eq!(time_in_offset(ts, offset), expected_time);
        }
    }

    #[test]
    fn fast_formatting_matches_chrono() {
        // Direct date/time writers must agree with chrono's strftime for
        // ordinary instants, pre-1970 ones and the far ends of the range.
        for ts in [
            -8_000_000_000_000,
            -2_208_988_800,
            -86_400,
            -1,
            0,
            1,
            951_782_400,
            1_700_000_000,
            4_102_444_800,
            8_000_000_000_000,
        ] {
            for offset in [-1439, -720, -330, 0, 60, 330, 540, 840, 1439] {
                let expected_date = format_in_offset(ts, offset, "%Y-%m-%d");
                let expected_time = format_in_offset(ts, offset, "%H:%M:%S");
                assert_eq!(date_in_offset(ts, offset), expected_date, "{ts} {offset}");
                assert_eq!(time_in_offset(ts, offset), expected_time, "{ts} {offset}");
                assert_eq!(
                    format_rfc3339_offset(ts, offset, 3),
                    format!(
                        "{expected_date}T{expected_time}.000{}",
                        offset_format(offset)
                    ),
                    "{ts} {offset}"
                );
            }
        }
    }
}

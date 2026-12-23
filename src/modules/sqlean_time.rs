//! sqlean-compatible helpers (sqlean_time).
//!
//! Port of sqlean 0.30.0's `time` extension (Postgres compatibility layer):
//! `now`, `age`, `date_add`, `date_part`, `make_date`, `make_timestamp` and
//! `to_timestamp`. Time values are 13-byte blobs (version 1, big-endian
//! seconds since year 1, big-endian nanoseconds), exactly like sqlean.
//! Durations (`age` results, `date_add` modifiers) are int64 nanoseconds.

use rusqlite::functions::FunctionFlags;
use rusqlite::types::Value;
use rusqlite::Connection;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::util::err;

pub fn register(db: &Connection) -> rusqlite::Result<()> {
    // now() is not deterministic.
    db.create_scalar_function("now", 0, FunctionFlags::SQLITE_UTF8, |_ctx| {
        Ok(Value::Blob(time_to_blob(time_now()).to_vec()))
    })?;
    db.create_scalar_function("age", 2, flags(), |ctx| {
        Ok(match (arg_time(ctx, 0)?, arg_time(ctx, 1)?) {
            (Some(t), Some(u)) => Value::Integer(time_sub(t, u)),
            _ => Value::Null,
        })
    })?;
    db.create_scalar_function("date_add", 2, flags(), |ctx| {
        Ok(match (arg_time(ctx, 0)?, arg_int64(ctx, 1)?) {
            (Some(t), Some(d)) => Value::Blob(time_to_blob(time_add(t, d)).to_vec()),
            _ => Value::Null,
        })
    })?;
    db.create_scalar_function("date_part", 2, flags(), |ctx| {
        // NULL in either argument wins over every other check.
        if matches!(ctx.get::<Value>(0)?, Value::Null)
            || matches!(ctx.get::<Value>(1)?, Value::Null)
        {
            return Ok(Value::Null);
        }
        // A blob field name is an error; any other value is converted to text.
        let field = match ctx.get::<Value>(0)? {
            Value::Blob(_) => return Err(err("field name should be text")),
            Value::Null => unreachable!(),
            Value::Text(s) => s,
            Value::Integer(i) => i.to_string(),
            Value::Real(r) => sqlite_real_text(r),
        };
        let t = match arg_time(ctx, 1)? {
            Some(t) => t,
            None => return Ok(Value::Null),
        };
        field_value(t, &field)
    })?;
    db.create_scalar_function("make_date", 3, flags(), |ctx| {
        let args = int_args(ctx, 3)?;
        Ok(match args {
            Some(p) => Value::Blob(
                time_to_blob(time_date(p[0], p[1], p[2], 0, 0, 0, 0, TIMEX_UTC)).to_vec(),
            ),
            None => Value::Null,
        })
    })?;
    db.create_scalar_function("make_timestamp", 6, flags(), |ctx| {
        let args = int_args(ctx, 6)?;
        Ok(match args {
            Some(p) => Value::Blob(
                time_to_blob(time_date(p[0], p[1], p[2], p[3], p[4], p[5], 0, TIMEX_UTC)).to_vec(),
            ),
            None => Value::Null,
        })
    })?;
    db.create_scalar_function("to_timestamp", 1, flags(), |ctx| {
        Ok(match arg_int64(ctx, 0)? {
            Some(sec) => Value::Blob(time_to_blob(time_unix(sec, 0)).to_vec()),
            None => Value::Null,
        })
    })?;
    Ok(())
}

fn flags() -> FunctionFlags {
    FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC
}

/// Any of the `n` arguments is NULL -> `None`; otherwise every argument must
/// be an integer (C `int` range, like sqlean's `arg_int`), else `None`.
fn int_args(
    ctx: &rusqlite::functions::Context<'_>,
    n: usize,
) -> rusqlite::Result<Option<[i64; 8]>> {
    let mut parts = [0i64; 8];
    for (i, part) in parts.iter_mut().enumerate().take(n) {
        match arg_int64(ctx, i)? {
            Some(v) if (i32::MIN as i64..=i32::MAX as i64).contains(&v) => *part = v,
            _ => return Ok(None),
        }
    }
    Ok(Some(parts))
}

/// A time blob argument, or `None` when it is not a valid 13-byte time blob.
fn arg_time(ctx: &rusqlite::functions::Context<'_>, i: usize) -> rusqlite::Result<Option<Time>> {
    match ctx.get::<Value>(i)? {
        Value::Blob(bytes) if bytes.len() == TIMEX_BLOB_SIZE => Ok(time_blob(&bytes)),
        _ => Ok(None),
    }
}

/// An integer argument, converting numeric text like `sqlite3_value_numeric_type`.
/// Reals are never integers here (SQLite reports them as FLOAT).
fn arg_int64(ctx: &rusqlite::functions::Context<'_>, i: usize) -> rusqlite::Result<Option<i64>> {
    Ok(match ctx.get::<Value>(i)? {
        Value::Integer(n) => Some(n),
        Value::Text(s) => text_to_int(&s),
        _ => None,
    })
}

/// SQLite's numeric affinity for text: whitespace around an integer literal is
/// accepted; a decimal point or exponent makes it a FLOAT (rejected here).
fn text_to_int(s: &str) -> Option<i64> {
    s.trim_matches(|c: char| c.is_ascii_whitespace())
        .parse::<i64>()
        .ok()
}

/// SQLite's `%!.15g` rendering of a REAL, used when a REAL is read as text.
///
/// Renders 15 significant digits with `%g` notation selection (fixed for
/// exponents in [-4, 14], scientific otherwise), trailing zeros removed and
/// at least one fractional digit, mirroring `sqlite3_value_text`.
fn sqlite_real_text(x: f64) -> String {
    if x == 0.0 {
        return "0.0".to_string();
    }
    if !x.is_finite() {
        return if x.is_nan() {
            "NaN".to_string()
        } else if x > 0.0 {
            "Inf".to_string()
        } else {
            "-Inf".to_string()
        };
    }
    let sign = if x < 0.0 { "-" } else { "" };
    // 18 significant digits, scientific form: "d.ddddddddddddddddde<exp>"
    let sci = format!("{:.17e}", x.abs());
    let (mant, exp) = sci.split_once('e').unwrap();
    let mut exp: i32 = exp.parse().unwrap();
    let mut digits: Vec<u8> = mant.bytes().filter(|b| *b != b'.').collect();

    // Round to 15 digits, half away from zero, like SQLite's carry loop.
    if digits[15] >= b'5' {
        let mut j = 14;
        loop {
            digits[j] += 1;
            if digits[j] <= b'9' {
                break;
            }
            digits[j] = b'0';
            if j == 0 {
                digits.insert(0, b'1');
                exp += 1;
                break;
            }
            j -= 1;
        }
    }
    digits.truncate(15);
    while digits.len() > 1 && *digits.last().unwrap() == b'0' {
        digits.pop();
    }
    let text = String::from_utf8(digits).unwrap();

    // %g: fixed notation for exponents in [-4, 14], scientific otherwise.
    let mut out = String::from(sign);
    if !(-4..15).contains(&exp) {
        out.push_str(&text[..1]);
        out.push('.');
        if text.len() > 1 {
            out.push_str(&text[1..]);
        } else {
            out.push('0');
        }
        out.push('e');
        out.push(if exp < 0 { '-' } else { '+' });
        out.push_str(&format!("{:02}", exp.abs()));
    } else if exp >= 0 {
        let point = (exp + 1) as usize;
        if text.len() <= point {
            out.push_str(&text);
            for _ in text.len()..point {
                out.push('0');
            }
            out.push_str(".0");
        } else {
            out.push_str(&text[..point]);
            out.push('.');
            out.push_str(&text[point..]);
        }
    } else {
        out.push_str("0.");
        for _ in 0..(-exp - 1) {
            out.push('0');
        }
        out.push_str(&text);
    }
    out
}

// ---------------------------------------------------------------------------
// Time value (port of sqlean's src/time/time.c)
// ---------------------------------------------------------------------------

const TIMEX_BLOB_SIZE: usize = 13;
const TIMEX_UTC: i64 = 0;

const SECONDS_PER_MINUTE: i64 = 60;
const SECONDS_PER_HOUR: i64 = 3600;
const SECONDS_PER_DAY: i64 = 86400;
const SECONDS_PER_WEEK: i64 = 604800;
const DAYS_PER_400_YEARS: u64 = 146_097;
const DAYS_PER_100_YEARS: u64 = 36_524;
const DAYS_PER_4_YEARS: u64 = 1_461;
const ABSOLUTE_ZERO_YEAR: i64 = -292_277_022_399;
const ABSOLUTE_TO_INTERNAL: i64 = -9_223_371_966_579_724_800;
const INTERNAL_TO_ABSOLUTE: i64 = 9_223_371_966_579_724_800;
const UNIX_TO_INTERNAL: i64 = 62_135_596_800;
const INTERNAL_TO_UNIX: i64 = -62_135_596_800;
const NANOS: i64 = 1_000_000_000;

const DAYS_BEFORE: [u64; 13] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334, 365];

#[derive(Clone, Copy, Debug)]
struct Time {
    sec: i64,
    nsec: i32,
}

fn norm(hi: i64, lo: i64, base: i64) -> (i64, i64) {
    let (mut hi, mut lo) = (hi, lo);
    if lo < 0 {
        let n = (-lo - 1) / base + 1;
        hi -= n;
        lo += n * base;
    }
    if lo >= base {
        let n = lo / base;
        hi += n;
        lo -= n * base;
    }
    (hi, lo)
}

fn days_since_epoch(year: i64) -> u64 {
    let mut y = (year.wrapping_sub(ABSOLUTE_ZERO_YEAR)) as u64;
    let mut n = y / 400;
    y -= 400 * n;
    let mut d = DAYS_PER_400_YEARS * n;
    n = y / 100;
    y -= 100 * n;
    d += DAYS_PER_100_YEARS * n;
    n = y / 4;
    y -= 4 * n;
    d += DAYS_PER_4_YEARS * n;
    d += 365 * y;
    d
}

fn is_leap(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

fn uint32_to_int32(u: u32) -> i32 {
    if u <= i32::MAX as u32 {
        u as i32
    } else {
        -1 - (u32::MAX - u) as i32
    }
}

fn unix_sec(t: Time) -> i64 {
    (t.sec as u64).wrapping_add(INTERNAL_TO_UNIX as u64) as i64
}

fn unix_time(sec: i64, nsec: i32) -> Time {
    Time {
        sec: (sec as u64).wrapping_add(UNIX_TO_INTERNAL as u64) as i64,
        nsec,
    }
}

fn abs_time(t: Time) -> u64 {
    (t.sec as u64).wrapping_add(INTERNAL_TO_ABSOLUTE as u64)
}

fn abs_weekday(abs: u64) -> u32 {
    let sec = abs.wrapping_add(SECONDS_PER_DAY as u64) % SECONDS_PER_WEEK as u64;
    (sec / SECONDS_PER_DAY as u64) as u32
}

fn abs_date(abs: u64) -> (i32, i32) {
    let mut d = abs / SECONDS_PER_DAY as u64;
    let mut n = d / DAYS_PER_400_YEARS;
    let mut y = 400 * n;
    d -= DAYS_PER_400_YEARS * n;
    n = d / DAYS_PER_100_YEARS;
    n -= n >> 2;
    y += 100 * n;
    d -= DAYS_PER_100_YEARS * n;
    n = d / DAYS_PER_4_YEARS;
    y += 4 * n;
    d -= DAYS_PER_4_YEARS * n;
    n = d / 365;
    n -= n >> 2;
    y += n;
    d -= 365 * n;
    let year = uint32_to_int32(y.wrapping_add(ABSOLUTE_ZERO_YEAR as u64) as u32);
    (year, d as i32)
}

fn abs_date_full(abs: u64) -> (i32, i32, i32, i32) {
    let (year, yday) = abs_date(abs);
    let mut day = yday;
    if is_leap(year as i64) {
        if day > 31 + 29 - 1 {
            day -= 1;
        } else if day == 31 + 29 - 1 {
            return (year, 2, 29, yday);
        }
    }
    let mut month = (day / 31) as usize;
    let end = DAYS_BEFORE[month + 1] as i32;

    let begin = if day >= end {
        month += 1;
        end
    } else {
        DAYS_BEFORE[month] as i32
    };
    month += 1;
    (year, month as i32, day - begin + 1, yday)
}

fn time_now() -> Time {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => unix_time(d.as_secs() as i64, d.subsec_nanos() as i32),
        Err(e) => {
            // Before the Unix epoch: rarely reachable, mirror a negative offset.
            let d = e.duration();
            let sec = -(d.as_secs() as i64) - if d.subsec_nanos() > 0 { 1 } else { 0 };
            let nsec = if d.subsec_nanos() > 0 {
                1_000_000_000 - d.subsec_nanos() as i32
            } else {
                0
            };
            unix_time(sec, nsec)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn time_date64(
    year: i64,
    month: i64,
    day: i64,
    hour: i64,
    min: i64,
    sec: i64,
    nsec: i64,
    offset_sec: i64,
) -> Time {
    let (year64, month64) = norm(year, month - 1, 12);
    let month = month64 + 1;

    let (sec64, nsec64) = norm(sec, nsec, NANOS);
    let (min64, sec64) = norm(min, sec64, 60);
    let (hour64, min64) = norm(hour, min64, 60);
    let (day64, hour64) = norm(day, hour64, 24);

    let mut d = days_since_epoch(year64);
    d = d.wrapping_add(DAYS_BEFORE[(month - 1) as usize]);
    if is_leap(year64) && month >= 3 {
        d = d.wrapping_add(1);
    }
    d = d.wrapping_add((day64 - 1) as u64);

    let mut abs = d.wrapping_mul(SECONDS_PER_DAY as u64);
    abs = abs.wrapping_add((hour64 * SECONDS_PER_HOUR + min64 * SECONDS_PER_MINUTE + sec64) as u64);
    abs = abs.wrapping_sub(offset_sec as u64);

    Time {
        sec: abs.wrapping_add(ABSOLUTE_TO_INTERNAL as u64) as i64,
        nsec: nsec64 as i32,
    }
}

#[allow(clippy::too_many_arguments)] // Mirrors the SQL time_date() argument order one-to-one.
fn time_date(
    year: i64,
    month: i64,
    day: i64,
    hour: i64,
    min: i64,
    sec: i64,
    nsec: i64,
    offset_sec: i64,
) -> Time {
    time_date64(year, month, day, hour, min, sec, nsec, offset_sec)
}

fn time_unix(sec: i64, nsec: i64) -> Time {
    let mut sec = sec;
    let mut nsec = nsec;
    if !(0..NANOS).contains(&nsec) {
        let n = nsec / NANOS;
        sec = sec.wrapping_add(n);
        nsec -= n * NANOS;
        if nsec < 0 {
            nsec += NANOS;
            sec = sec.wrapping_sub(1);
        }
    }
    unix_time(sec, nsec as i32)
}

fn time_to_unix(t: Time) -> i64 {
    unix_sec(t)
}

fn time_get_year(t: Time) -> i32 {
    abs_date(abs_time(t)).0
}

fn time_get_month(t: Time) -> i32 {
    abs_date_full(abs_time(t)).1
}

fn time_get_day(t: Time) -> i32 {
    abs_date_full(abs_time(t)).2
}

fn time_get_hour(t: Time) -> i32 {
    ((abs_time(t) % SECONDS_PER_DAY as u64) / SECONDS_PER_HOUR as u64) as i32
}

fn time_get_minute(t: Time) -> i32 {
    ((abs_time(t) % SECONDS_PER_HOUR as u64) / SECONDS_PER_MINUTE as u64) as i32
}

fn time_get_second(t: Time) -> i32 {
    (abs_time(t) % SECONDS_PER_MINUTE as u64) as i32
}

fn time_get_nano(t: Time) -> i32 {
    t.nsec
}

fn time_get_weekday(t: Time) -> i32 {
    abs_weekday(abs_time(t)) as i32
}

fn time_get_yearday(t: Time) -> i32 {
    abs_date(abs_time(t)).1 + 1
}

fn time_get_isoweek(t: Time) -> (i32, i32) {
    let mut abs = abs_time(t);
    let mut d = 4 - abs_weekday(abs) as i32; // Thursday = 4
    if d == 4 {
        d = -3;
    }
    abs = abs.wrapping_add((d as i64 * SECONDS_PER_DAY) as u64);
    let (year, yday) = abs_date(abs);
    (year, yday / 7 + 1)
}

fn time_add(t: Time, d: i64) -> Time {
    let mut dsec = d / NANOS;
    let mut nsec = t.nsec as i64 + d % NANOS;
    if nsec >= NANOS {
        dsec = dsec.wrapping_add(1);
        nsec -= NANOS;
    } else if nsec < 0 {
        dsec = dsec.wrapping_sub(1);
        nsec += NANOS;
    }
    let sec = if dsec > 0 && t.sec > i64::MAX - dsec {
        nsec = 999_999_999;
        i64::MAX
    } else if dsec < 0 && t.sec < i64::MIN - dsec {
        nsec = 0;
        i64::MIN
    } else {
        t.sec.wrapping_add(dsec)
    };
    Time {
        sec,
        nsec: nsec as i32,
    }
}

fn time_before(t: Time, u: Time) -> bool {
    t.sec < u.sec || (t.sec == u.sec && t.nsec < u.nsec)
}

fn time_equal(t: Time, u: Time) -> bool {
    t.sec == u.sec && t.nsec == u.nsec
}

fn time_sub(t: Time, u: Time) -> i64 {
    let sec = (t.sec as u64).wrapping_sub(u.sec as u64);
    let d = sec
        .wrapping_mul(NANOS as u64)
        .wrapping_add((t.nsec as i64 - u.nsec as i64) as u64) as i64;
    if time_equal(time_add(u, d), t) {
        d
    } else if time_before(t, u) {
        i64::MIN
    } else {
        i64::MAX
    }
}

fn time_blob(buf: &[u8]) -> Option<Time> {
    if buf.len() != TIMEX_BLOB_SIZE || buf[0] != 1 {
        return None;
    }
    let mut sec: u64 = 0;
    for b in &buf[1..9] {
        sec = (sec << 8) | *b as u64;
    }
    let mut nsec: u32 = 0;
    for b in &buf[9..13] {
        nsec = (nsec << 8) | *b as u32;
    }
    if nsec > 999_999_999 {
        return None;
    }
    Some(Time {
        sec: sec as i64,
        nsec: nsec as i32,
    })
}

fn time_to_blob(t: Time) -> [u8; TIMEX_BLOB_SIZE] {
    let sec = t.sec as u64;
    let nsec = t.nsec as u32;
    let mut buf = [0u8; TIMEX_BLOB_SIZE];
    buf[0] = 1;
    for (i, b) in buf[1..9].iter_mut().enumerate() {
        *b = (sec >> (56 - 8 * i)) as u8;
    }
    for (i, b) in buf[9..13].iter_mut().enumerate() {
        *b = (nsec >> (24 - 8 * i)) as u8;
    }
    buf
}

// ---------------------------------------------------------------------------
// Field extraction (port of sqlean's get_field)
// ---------------------------------------------------------------------------

fn field_value(t: Time, field: &str) -> rusqlite::Result<Value> {
    if field == "millennium" {
        return Ok(Value::Integer((time_get_year(t) / 1000) as i64));
    }
    if field == "century" {
        return Ok(Value::Integer((time_get_year(t) / 100) as i64));
    }
    if field.starts_with("decade") {
        return Ok(Value::Integer((time_get_year(t) / 10) as i64));
    }

    if field == "year" || field == "years" {
        return Ok(Value::Integer(time_get_year(t) as i64));
    }
    if field.starts_with("quarter") {
        return Ok(Value::Integer(((time_get_month(t) - 1) / 3 + 1) as i64));
    }
    if field.starts_with("month") {
        return Ok(Value::Integer(time_get_month(t) as i64));
    }
    if field == "day" || field == "days" {
        return Ok(Value::Integer(time_get_day(t) as i64));
    }

    if field.starts_with("hour") {
        return Ok(Value::Integer(time_get_hour(t) as i64));
    }
    if field.starts_with("minute") {
        return Ok(Value::Integer(time_get_minute(t) as i64));
    }
    if field.starts_with("second") {
        let sec = time_get_second(t) as f64 + t.nsec as f64 / 1e9;
        return Ok(Value::Real(sec));
    }
    if field.starts_with("milli") {
        return Ok(Value::Integer((time_get_nano(t) / 1_000_000) as i64));
    }
    if field.starts_with("micro") {
        return Ok(Value::Integer((time_get_nano(t) / 1_000) as i64));
    }
    if field.starts_with("nano") {
        return Ok(Value::Integer(time_get_nano(t) as i64));
    }

    if field == "isoyear" {
        return Ok(Value::Integer(time_get_isoweek(t).0 as i64));
    }
    if field == "isoweek" || field == "week" {
        return Ok(Value::Integer(time_get_isoweek(t).1 as i64));
    }
    if field == "isodow" {
        let wd = time_get_weekday(t);
        return Ok(Value::Integer((if wd == 0 { 7 } else { wd }) as i64));
    }
    if field == "yearday" || field == "doy" || field == "dayofyear" {
        return Ok(Value::Integer(time_get_yearday(t) as i64));
    }
    if field == "weekday" || field == "dow" || field == "dayofweek" {
        return Ok(Value::Integer(time_get_weekday(t) as i64));
    }
    if field == "epoch" {
        let epoch = time_to_unix(t) as f64 + t.nsec as f64 / 1e9;
        return Ok(Value::Real(epoch));
    }

    Err(err(&format!("unknown field: {field}")))
}

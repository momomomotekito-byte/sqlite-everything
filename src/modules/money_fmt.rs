//! Money helpers: currency symbols, formatting, parsing, rounding and fair
//! cent-level splitting/allocation of an amount.
//!
//! Enabled through the `money_fmt` feature.

use crate::util::{err, flags};
use rusqlite::{functions::Context, types::Value, Result};
use std::borrow::Cow;

/// Register all money functions on a connection.
pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("money_symbol", 1, flags(), |ctx| {
        Ok(money_symbol(&arg_text(ctx, 0)?))
    })?;
    db.create_scalar_function("money_fmt", 2, flags(), |ctx| {
        Ok(money_fmt(arg_num(ctx, 0)?, &arg_text(ctx, 1)?))
    })?;
    db.create_scalar_function("money_parse", 1, flags(), |ctx| {
        Ok(money_parse(&arg_text(ctx, 0)?))
    })?;
    db.create_scalar_function("money_round", 2, flags(), |ctx| {
        Ok(money_round(arg_num(ctx, 0)?, arg_int(ctx, 1)?))
    })?;
    db.create_scalar_function("money_split", 2, flags(), |ctx| {
        Ok(money_split(arg_num(ctx, 0)?, arg_int(ctx, 1)?))
    })?;
    db.create_scalar_function("money_allocate", 2, flags(), |ctx| {
        Ok(money_allocate(arg_num(ctx, 0)?, &arg_text(ctx, 1)?))
    })?;
    db.create_scalar_function("money_abs", 1, flags(), |ctx| {
        Ok(money_abs(arg_num(ctx, 0)?))
    })?;
    db.create_scalar_function("money_compare", 2, flags(), |ctx| {
        Ok(money_compare(arg_num(ctx, 0)?, arg_num(ctx, 1)?))
    })?;
    db.create_scalar_function("money_sum", 1, flags(), |ctx| {
        Ok(money_sum(&arg_text(ctx, 0)?))
    })?;
    db.create_scalar_function("money_to_cents", 1, flags(), |ctx| {
        Ok(money_to_cents(arg_num(ctx, 0)?))
    })?;
    db.create_scalar_function("money_from_cents", 1, flags(), |ctx| {
        Ok(money_from_cents(arg_int(ctx, 0)?))
    })?;
    Ok(())
}

/// Numeric argument that also accepts numeric TEXT such as '12.5'.
fn arg_num(ctx: &Context<'_>, i: usize) -> Result<f64> {
    match ctx.get::<Option<f64>>(i) {
        Ok(Some(v)) => Ok(v),
        Ok(None) => Err(err("expected a numeric argument")),
        Err(_) => {
            let text: String = ctx.get(i)?;
            text.trim()
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
                .ok_or_else(|| err("expected a numeric argument"))
        }
    }
}

/// Integer argument that also accepts TEXT such as '3' (or '3.0', truncated).
fn arg_int(ctx: &Context<'_>, i: usize) -> Result<i64> {
    match ctx.get::<Option<i64>>(i) {
        Ok(Some(v)) => Ok(v),
        Ok(None) => Err(err("expected an integer argument")),
        Err(_) => {
            let text: String = ctx.get(i)?;
            let t = text.trim();
            if let Ok(v) = t.parse::<i64>() {
                return Ok(v);
            }
            t.parse::<f64>()
                .map(|f| f as i64)
                .map_err(|_| err("expected an integer argument"))
        }
    }
}

/// TEXT argument; INTEGER/REAL values are rendered as their text form.
fn arg_text(ctx: &Context<'_>, i: usize) -> Result<String> {
    match ctx.get::<Option<String>>(i) {
        Ok(Some(v)) => Ok(v),
        Ok(None) => Err(err("expected a text argument")),
        Err(_) => match ctx.get::<Value>(i)? {
            Value::Integer(v) => Ok(v.to_string()),
            Value::Real(v) => Ok(v.to_string()),
            Value::Text(v) => Ok(v),
            _ => Err(err("expected a text argument")),
        },
    }
}

/// Symbol of a known ISO code, matched case-insensitively and without
/// allocating an upper-case copy first.
fn known_symbol(code: &str) -> Option<&'static str> {
    const TABLE: [(&str, &str); 5] = [
        ("USD", "$"),
        ("EUR", "€"),
        ("JPY", "¥"),
        ("GBP", "£"),
        ("BTC", "₿"),
    ];
    TABLE
        .iter()
        .find(|(iso, _)| code.eq_ignore_ascii_case(iso))
        .map(|(_, symbol)| *symbol)
}

/// Map an ISO currency code to its symbol. Unknown codes are returned as-is.
pub fn money_symbol(code: &str) -> String {
    match known_symbol(code.trim()) {
        Some(symbol) => symbol.to_string(),
        None => code.to_string(),
    }
}

/// Format an amount with its currency symbol, thousands separators and two
/// decimals. JPY has no minor unit, so it is shown with zero decimals.
/// Non-finite amounts render as "NaN", "inf" or "-inf".
pub fn money_fmt(amount: f64, code: &str) -> String {
    if !amount.is_finite() {
        return if amount.is_nan() {
            "NaN".to_string()
        } else if amount > 0.0 {
            "inf".to_string()
        } else {
            "-inf".to_string()
        };
    }
    let trimmed = code.trim();
    // Unknown codes are shown in their trimmed upper-case form, as before.
    let symbol: Cow<'_, str> = match known_symbol(trimmed) {
        Some(symbol) => Cow::Borrowed(symbol),
        None => Cow::Owned(trimmed.to_ascii_uppercase()),
    };
    if trimmed.eq_ignore_ascii_case("JPY") {
        // Round straight to whole yen. Going through cents first would
        // double-round: 0.499 -> 0.50 cents-wise -> 1 yen, although 0.499 is
        // closer to 0 yen.
        let yen = money_round(amount, 0);
        let mut out = String::with_capacity(symbol.len() + 24);
        if yen < 0.0 {
            out.push('-');
        }
        out.push_str(&symbol);
        push_grouped(&mut out, yen.abs() as u64);
        return out;
    }
    let cents = to_cents(amount);
    let (sign, mag) = split_cents(cents);
    let mut out = String::with_capacity(symbol.len() + 24);
    if sign < 0 {
        out.push('-');
    }
    out.push_str(&symbol);
    push_grouped(&mut out, mag / 100);
    out.push('.');
    push_two_digits(&mut out, (mag % 100) as u8);
    out
}

/// Parse a human money string into a number. Currency symbols, commas and
/// whitespace are removed first; a value wrapped in parentheses is negative,
/// as in accounting notation. Returns None when the rest is not a number.
pub fn money_parse(text: &str) -> Option<f64> {
    let trimmed = text.trim();
    let (body, paren_negative) = match trimmed.strip_prefix('(').and_then(|t| t.strip_suffix(')')) {
        Some(inner) => (inner, true),
        None => (trimmed, false),
    };
    // One pass over the input: drop whitespace, commas and currency symbols
    // into a small stack buffer. Only unusually long input spills to the heap,
    // so ordinary money strings are parsed without any allocation.
    const STACK: usize = 64;
    let mut buf = [0u8; STACK];
    let mut len = 0usize;
    let mut spill: Option<String> = None;
    let mut any = false;
    for ch in body.chars() {
        if ch.is_whitespace() || ch == ',' || is_currency_symbol(ch) {
            continue;
        }
        any = true;
        let mut enc = [0u8; 4];
        let bytes = ch.encode_utf8(&mut enc).as_bytes();
        if let Some(out) = spill.as_mut() {
            out.push(ch);
        } else if len + bytes.len() <= STACK {
            buf[len..len + bytes.len()].copy_from_slice(bytes);
            len += bytes.len();
        } else {
            // Complete characters were appended above, so the buffer is
            // valid UTF-8 and the head can be moved to the heap as-is.
            let mut out = String::with_capacity(body.len());
            out.push_str(std::str::from_utf8(&buf[..len]).ok()?);
            out.push(ch);
            spill = Some(out);
        }
    }
    if !any {
        return None;
    }
    let cleaned = match spill.as_deref() {
        Some(out) => out,
        None => std::str::from_utf8(&buf[..len]).ok()?,
    };
    let mut value = cleaned.parse::<f64>().ok().filter(|v| v.is_finite())?;
    if paren_negative && value > 0.0 {
        value = -value;
    }
    Some(value)
}

/// Round half away from zero at the requested number of decimals.
pub fn money_round(amount: f64, decimals: i64) -> f64 {
    if !amount.is_finite() {
        return amount;
    }
    let places = decimals.clamp(0, 10) as i32;
    let factor = 10f64.powi(places);
    let scaled = amount * factor;
    if !scaled.is_finite() {
        // The scaling overflowed; the amount is already far beyond the
        // precision of `decimals`, so return it untouched.
        return amount;
    }
    // Binary floating point puts exact halves a hair below the halfway point
    // (1.005 * 100 = 100.4999...), so nudge values that sit within rounding
    // noise of a half. The nudge is capped well below 0.5 so it can never
    // corrupt a value that merely lies near an integer. Adding it
    // unconditionally (branch-free) is safe: it only changes the rounded
    // result when the value already sits within this tolerance of a half.
    let tol = (scaled.abs() * f64::EPSILON).clamp(1e-9, 1e-6);
    (scaled + tol.copysign(scaled)).round() / factor
}

/// Split an amount into n fair parts at cent precision. Leftover cents go to
/// the leading parts, e.g. 10.00 over 3 parts is "3.34|3.33|3.33".
pub fn money_split(amount: f64, n: i64) -> String {
    if n <= 0 || !amount.is_finite() {
        return String::new();
    }
    // Cap the part count so a hostile argument cannot exhaust memory.
    let n = n.min(1_000_000) as u64;
    let cents = to_cents(amount);
    let (sign, mag) = split_cents(cents);
    let base = mag / n;
    let rem = mag % n;
    // At most two distinct part values are rendered once (on the stack) and
    // then repeated, instead of formatting every one of the n parts.
    let width = cents_width(sign, base + u64::from(rem > 0));
    let mut out = String::with_capacity((n as usize).saturating_mul(width + 1));
    let mut hi_buf = [0u8; CENTS_MAX];
    let mut lo_buf = [0u8; CENTS_MAX];
    let hi = std::str::from_utf8(render_cents(&mut hi_buf, sign, base + 1)).unwrap_or("");
    let lo = std::str::from_utf8(render_cents(&mut lo_buf, sign, base)).unwrap_or("");
    for i in 0..n {
        if i > 0 {
            out.push('|');
        }
        out.push_str(if i < rem { hi } else { lo });
    }
    out
}

/// Allocate an amount across ratios such as "3,2,1" at cent precision.
/// Leftover cents go to the leading parts.
pub fn money_allocate(amount: f64, ratios: &str) -> String {
    if !amount.is_finite() {
        return String::new();
    }
    let weights: Vec<f64> = ratios
        .split(',')
        .map(|p| p.trim().parse::<f64>().unwrap_or(0.0))
        .map(|w| if w.is_finite() && w > 0.0 { w } else { 0.0 })
        .collect();
    // Normalise by the largest weight before scaling to integers: every
    // scaled weight is then <= 1_000_000, so neither the weighted products
    // nor their sum can overflow u128, even for ratios near f64::MAX.
    let max_weight = weights.iter().copied().fold(0.0f64, f64::max);
    if max_weight <= 0.0 {
        return String::new();
    }
    let scaled_weight = |w: f64| ((w / max_weight) * 1_000_000.0).round() as u128;
    let total_scaled: u128 = weights.iter().map(|w| scaled_weight(*w)).sum();
    if total_scaled == 0 {
        return String::new();
    }
    let cents = to_cents(amount);
    let (sign, mag) = split_cents(cents);
    let mut parts: Vec<u64> = weights
        .iter()
        .map(|w| (mag as u128 * scaled_weight(*w) / total_scaled) as u64)
        .collect();
    let mut assigned: u64 = parts.iter().sum();
    // The flooring above loses less than one cent per part, so this loop runs
    // fewer than parts.len() times.
    let mut i = 0usize;
    while assigned < mag {
        let idx = i % parts.len();
        parts[idx] += 1;
        assigned += 1;
        i += 1;
    }
    let max_part = parts.iter().copied().max().unwrap_or(0);
    let width = cents_width(sign, max_part);
    let mut out = String::with_capacity(parts.len().saturating_mul(width + 1));
    for (i, p) in parts.iter().enumerate() {
        if i > 0 {
            out.push('|');
        }
        push_cents(&mut out, sign, *p);
    }
    out
}

/// Absolute amount; non-finite values pass through unchanged.
pub fn money_abs(amount: f64) -> f64 {
    amount.abs()
}

/// Compare two amounts at cent precision, returning -1, 0 or 1. Values that
/// differ by less than a cent compare equal. Non-finite values are ordered
/// with `f64::total_cmp`.
pub fn money_compare(a: f64, b: f64) -> i64 {
    let ord = if a.is_finite() && b.is_finite() {
        money_round(a, 2).partial_cmp(&money_round(b, 2))
    } else {
        Some(a.total_cmp(&b))
    };
    match ord {
        Some(std::cmp::Ordering::Less) => -1,
        Some(std::cmp::Ordering::Greater) => 1,
        _ => 0,
    }
}

/// Sum a list of money values separated by ',' (or ';'/'|' when present,
/// which avoids clashing with thousands separators). Returns None when an
/// entry cannot be parsed or the total is not finite.
///
/// Values are accumulated as exact integer cents, which keeps sums such as
/// "0.1,0.2" at the correct 0.3 instead of 0.30000000000000004. Entries that
/// are not exactly cent-representable (or a cents overflow) fall back to the
/// plain floating-point total, so those keep their previous result.
pub fn money_sum(amounts: &str) -> Option<f64> {
    // One pass decides the separator: ';' wins over '|', as before.
    let mut has_semi = false;
    let mut has_pipe = false;
    for b in amounts.bytes() {
        has_semi |= b == b';';
        has_pipe |= b == b'|';
        if has_semi {
            break;
        }
    }
    let sep = if has_semi {
        ';'
    } else if has_pipe {
        '|'
    } else {
        ','
    };
    let mut cents: i64 = 0;
    let mut total = 0.0f64;
    let mut cents_exact = true;
    for part in amounts.split(sep) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let value = money_parse(part)?;
        total += value;
        if cents_exact {
            let c = to_cents(value);
            if c as f64 / 100.0 != value {
                cents_exact = false;
            } else {
                match cents.checked_add(c) {
                    Some(next) => cents = next,
                    None => cents_exact = false,
                }
            }
        }
    }
    if !total.is_finite() {
        return None;
    }
    if cents_exact {
        Some(cents as f64 / 100.0)
    } else {
        Some(total)
    }
}

/// Amount in integer cents (see `to_cents`): rounds half away from zero,
/// maps NaN to 0 and saturates infinities/out-of-range values at the i64
/// bounds.
pub fn money_to_cents(amount: f64) -> i64 {
    to_cents(amount)
}

/// Convert integer cents back to an amount, e.g. 1234 -> 12.34.
pub fn money_from_cents(cents: i64) -> f64 {
    cents as f64 / 100.0
}

/// Convert an amount to integer cents, rounding halves away from zero.
fn to_cents(amount: f64) -> i64 {
    let scaled = amount * 100.0;
    if !scaled.is_finite() {
        // NaN -> 0; +/-inf (or an overflow) saturates at the i64 bounds.
        return if scaled.is_nan() {
            0
        } else if scaled > 0.0 {
            i64::MAX
        } else {
            i64::MIN
        };
    }
    // Nudge by a relative tolerance so binary noise just below a half
    // (1.005 * 100 = 100.4999...) still rounds away from zero. Adding it
    // unconditionally keeps this branch-free: it only changes the rounded
    // result when the value already sits within this tolerance of a half.
    let tol = (scaled.abs() * f64::EPSILON).clamp(1e-9, 1e-6);
    (scaled + tol.copysign(scaled)).round() as i64
}

/// Split cents into a sign and an unsigned magnitude, avoiding overflow on
/// `i64::MIN`.
fn split_cents(cents: i64) -> (i64, u64) {
    let sign = if cents < 0 { -1 } else { 1 };
    (sign, cents.unsigned_abs())
}

/// Number of characters `push_cents` emits for a part.
fn cents_width(sign: i64, mag: u64) -> usize {
    u64_digits(mag / 100) + 3 + usize::from(sign < 0 && mag != 0)
}

/// Decimal digit count of `value` (at least 1).
fn u64_digits(mut value: u64) -> usize {
    let mut digits = 1;
    while value >= 10 {
        value /= 10;
        digits += 1;
    }
    digits
}

/// Append exactly two decimal digits.
fn push_two_digits(out: &mut String, value: u8) {
    let buf = [b'0' + value / 10, b'0' + value % 10];
    if let Ok(text) = std::str::from_utf8(&buf) {
        out.push_str(text);
    }
}

/// Maximum length of a rendered cents value: sign + 20 digits + '.' + 2.
const CENTS_MAX: usize = 24;

/// Render cents as "1234.56" (no thousands separators) into a stack buffer.
fn render_cents(buf: &mut [u8; CENTS_MAX], sign: i64, mag: u64) -> &[u8] {
    let mut pos = CENTS_MAX;
    let frac = (mag % 100) as u8;
    pos -= 1;
    buf[pos] = b'0' + frac % 10;
    pos -= 1;
    buf[pos] = b'0' + frac / 10;
    pos -= 1;
    buf[pos] = b'.';
    let mut whole = mag / 100;
    loop {
        pos -= 1;
        buf[pos] = b'0' + (whole % 10) as u8;
        whole /= 10;
        if whole == 0 {
            break;
        }
    }
    if sign < 0 && mag != 0 {
        pos -= 1;
        buf[pos] = b'-';
    }
    &buf[pos..]
}

/// Append cents as "1234.56" (no thousands separators).
fn push_cents(out: &mut String, sign: i64, mag: u64) {
    let mut buf = [0u8; CENTS_MAX];
    if let Ok(text) = std::str::from_utf8(render_cents(&mut buf, sign, mag)) {
        out.push_str(text);
    }
}

/// Render cents as "1234.56" (no thousands separators). String-returning form
/// kept for the tests; hot paths use `push_cents` into an existing buffer.
#[allow(dead_code)]
fn format_cents(sign: i64, mag: u64) -> String {
    let mut out = String::with_capacity(24);
    push_cents(&mut out, sign, mag);
    out
}

/// Append thousands separators to an unsigned integer, writing straight into
/// `out` (no intermediate digit string, no `format!`).
fn push_grouped(out: &mut String, value: u64) {
    let digits = u64_digits(value);
    let mut buf = [0u8; 26];
    let mut pos = 0usize;
    let mut divisor = 10u64.pow((digits - 1) as u32);
    let mut remaining = digits;
    loop {
        buf[pos] = b'0' + ((value / divisor) % 10) as u8;
        pos += 1;
        remaining -= 1;
        if remaining == 0 {
            break;
        }
        if remaining.is_multiple_of(3) {
            buf[pos] = b',';
            pos += 1;
        }
        divisor /= 10;
    }
    if let Ok(text) = std::str::from_utf8(&buf[..pos]) {
        out.push_str(text);
    }
}

/// True for characters commonly used as currency symbols.
fn is_currency_symbol(c: char) -> bool {
    matches!(
        c,
        '$' | '€'
            | '¥'
            | '£'
            | '₿'
            | '￥'
            | '₹'
            | '₽'
            | '₩'
            | '₪'
            | '₫'
            | '₴'
            | '₦'
            | '₱'
            | '฿'
            | '₡'
            | '₲'
            | '₵'
            | '₸'
            | '₺'
            | '₼'
            | '₾'
            | '¢'
            | '¤'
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

    #[test]
    fn symbol_maps_known_codes() -> rusqlite::Result<()> {
        let db = setup()?;
        let cases = [
            ("SELECT money_symbol('USD')", "$"),
            ("SELECT money_symbol('eur')", "€"),
            ("SELECT money_symbol('JPY')", "¥"),
            ("SELECT money_symbol('GBP')", "£"),
            ("SELECT money_symbol('BTC')", "₿"),
            ("SELECT money_symbol('CHF')", "CHF"),
        ];
        for (sql, want) in cases {
            let got: String = db.query_row(sql, [], |r| r.get(0))?;
            assert_eq!(got, want, "for {sql}");
        }
        Ok(())
    }

    #[test]
    fn fmt_uses_symbols_and_grouping() -> rusqlite::Result<()> {
        let db = setup()?;
        let usd: String = db.query_row("SELECT money_fmt(1234.56, 'USD')", [], |r| r.get(0))?;
        assert_eq!(usd, "$1,234.56");
        let eur: String = db.query_row("SELECT money_fmt(-1234.5, 'EUR')", [], |r| r.get(0))?;
        assert_eq!(eur, "-€1,234.50");
        let jpy: String = db.query_row("SELECT money_fmt(1234.56, 'JPY')", [], |r| r.get(0))?;
        assert_eq!(jpy, "¥1,235");
        let zero: String = db.query_row("SELECT money_fmt(0, 'USD')", [], |r| r.get(0))?;
        assert_eq!(zero, "$0.00");
        Ok(())
    }

    #[test]
    fn fmt_edge_cases() {
        // Negative amounts keep a single, consistent leading sign.
        assert_eq!(money_fmt(-1234.5, "USD"), "-$1,234.50");
        assert_eq!(money_fmt(-0.004, "USD"), "$0.00");
        assert_eq!(money_fmt(-0.005, "USD"), "-$0.01");
        // JPY rounds once, straight to whole yen.
        assert_eq!(money_fmt(0.499, "JPY"), "¥0");
        assert_eq!(money_fmt(0.5, "JPY"), "¥1");
        assert_eq!(money_fmt(-1234.5, "JPY"), "-¥1,235");
        // Non-finite input never turns into a bogus "$0.00".
        assert_eq!(money_fmt(f64::NAN, "USD"), "NaN");
        assert_eq!(money_fmt(f64::INFINITY, "USD"), "inf");
        assert_eq!(money_fmt(f64::NEG_INFINITY, "USD"), "-inf");
    }

    #[test]
    fn parse_strips_symbols_and_commas() -> rusqlite::Result<()> {
        let db = setup()?;
        let v: f64 = db.query_row("SELECT money_parse('$1,234.56')", [], |r| r.get(0))?;
        assert!((v - 1234.56).abs() < 1e-9);
        // The yen sign and spaces are stripped, leaving "-1000".
        let v: f64 = db.query_row("SELECT money_parse(' -¥ 1 000 ')", [], |r| r.get(0))?;
        assert!((v + 1000.0).abs() < 1e-9);
        let bad: i64 = db.query_row("SELECT money_parse('twelve') IS NULL", [], |r| r.get(0))?;
        assert_eq!(bad, 1);
        Ok(())
    }

    #[test]
    fn parse_parentheses_and_junk() {
        assert_eq!(money_parse("($1,234.56)"), Some(-1234.56));
        assert_eq!(money_parse("(5)"), Some(-5.0));
        assert_eq!(money_parse("(-5)"), Some(-5.0));
        assert_eq!(money_parse("$"), None);
        assert_eq!(money_parse(""), None);
        assert_eq!(money_parse("inf"), None);
        assert_eq!(money_parse("1.2.3"), None);
    }

    #[test]
    fn round_half_away_from_zero() -> rusqlite::Result<()> {
        let db = setup()?;
        let v: f64 = db.query_row("SELECT money_round(1.005, 2)", [], |r| r.get(0))?;
        assert_eq!(v, 1.01);
        let v: f64 = db.query_row("SELECT money_round(2.675, 2)", [], |r| r.get(0))?;
        assert_eq!(v, 2.68);
        let v: f64 = db.query_row("SELECT money_round(2.5, 0)", [], |r| r.get(0))?;
        assert_eq!(v, 3.0);
        let v: f64 = db.query_row("SELECT money_round(-2.5, 0)", [], |r| r.get(0))?;
        assert_eq!(v, -3.0);
        Ok(())
    }

    #[test]
    fn round_does_not_corrupt_huge_values() {
        // A relative epsilon nudge must not shift values whose ULP is large.
        assert_eq!(money_round(1e16, 2), 1e16);
        assert_eq!(money_round(1e18, 0), 1e18);
        assert_eq!(money_round(f64::INFINITY, 2), f64::INFINITY);
        // Decimals are clamped to a sane range.
        assert_eq!(money_round(1.23456, 100), 1.23456);
        assert_eq!(money_round(1.23456, -3), 1.0);
    }

    #[test]
    fn cents_conversion_rounds_half_away_from_zero() {
        assert_eq!(to_cents(1.005), 101);
        assert_eq!(to_cents(-1.005), -101);
        assert_eq!(to_cents(2.675), 268);
        assert_eq!(to_cents(0.004), 0);
        assert_eq!(to_cents(-0.004), 0);
        assert_eq!(to_cents(f64::NAN), 0);
        assert_eq!(to_cents(f64::INFINITY), i64::MAX);
        assert_eq!(to_cents(f64::NEG_INFINITY), i64::MIN);
        assert_eq!(to_cents(1e300), i64::MAX);
    }

    #[test]
    fn split_is_fair_and_exact() {
        assert_eq!(money_split(10.00, 3), "3.34|3.33|3.33");
        assert_eq!(money_split(0.05, 2), "0.03|0.02");
        assert_eq!(money_split(10.00, 0), "");
        assert_eq!(money_split(10.00, -1), "");
        assert_eq!(money_split(f64::NAN, 3), "");
        // Negative amounts split to parts that sum back to the amount.
        assert_eq!(money_split(-10.00, 3), "-3.34|-3.33|-3.33");
        assert_eq!(money_split(0.00, 2), "0.00|0.00");
    }

    #[test]
    fn split_handles_i64_min() {
        let (sign, mag) = split_cents(i64::MIN);
        assert_eq!(sign, -1);
        assert_eq!(mag, 9_223_372_036_854_775_808);
        assert_eq!(format_cents(sign, mag), "-92233720368547758.08");
        assert_eq!(split_cents(0), (1, 0));
        assert_eq!(format_cents(-1, 0), "0.00");
    }

    #[test]
    fn allocate_follows_ratios() {
        assert_eq!(money_allocate(10.00, "3,2,1"), "5.01|3.33|1.66");
        assert_eq!(money_allocate(100.00, "1,1,1"), "33.34|33.33|33.33");
        assert_eq!(money_allocate(10.00, "0,0"), "");
        // Ratios near f64::MAX are normalised instead of overflowing.
        assert_eq!(money_allocate(10.00, "1e308,1e308"), "5.00|5.00");
        assert_eq!(money_allocate(10.00, "nan,2"), "0.00|10.00");
        assert_eq!(money_allocate(-10.00, "3,2,1"), "-5.01|-3.33|-1.66");
    }

    #[test]
    fn new_helpers() {
        assert_eq!(money_abs(-2.5), 2.5);
        assert_eq!(money_abs(2.5), 2.5);
        assert_eq!(money_compare(1.001, 1.004), 0);
        assert_eq!(money_compare(1.004, 1.006), -1);
        assert_eq!(money_compare(2.0, 2.0), 0);
        assert_eq!(money_compare(f64::NEG_INFINITY, f64::INFINITY), -1);
        assert_eq!(money_sum("1.00,2.50"), Some(3.5));
        assert_eq!(money_sum(""), Some(0.0));
        assert_eq!(money_sum("1.00;2.00"), Some(3.0));
        assert_eq!(money_sum("$1.00|$2.00"), Some(3.0));
        assert_eq!(money_sum("1.00,oops"), None);
        assert_eq!(money_sum("1e308,1e308"), None);
        assert_eq!(money_to_cents(1.005), 101);
        assert_eq!(money_from_cents(101), 1.01);
        assert_eq!(money_from_cents(i64::MIN), -92233720368547758.08);
    }

    #[test]
    fn grouping_and_signs_at_boundaries() {
        assert_eq!(money_fmt(0.0, "USD"), "$0.00");
        assert_eq!(money_fmt(999.999, "USD"), "$1,000.00");
        assert_eq!(money_fmt(1234567.89, "USD"), "$1,234,567.89");
        assert_eq!(money_fmt(-0.001, "USD"), "$0.00");
        // u64 saturation on absurd JPY magnitudes still groups correctly.
        assert_eq!(
            money_fmt(u64::MAX as f64, "JPY"),
            "¥18,446,744,073,709,551,615"
        );
    }

    #[test]
    fn parse_handles_long_and_mixed_input() {
        let digits = "9".repeat(200);
        assert_eq!(money_parse(&digits), digits.parse::<f64>().ok());
        let junk = " $ ".repeat(50) + "123.45";
        assert_eq!(money_parse(&junk), Some(123.45));
        assert_eq!(money_parse(&"x".repeat(100)), None);
    }

    #[test]
    fn sum_is_exact_in_cents() {
        // Cent arithmetic removes the usual 0.1 + 0.2 drift.
        assert_eq!(money_sum("0.1,0.2"), Some(0.3));
        assert_eq!(money_sum("0.10;0.20"), Some(0.30));
        // Non-cent values keep the plain floating-point total.
        assert_eq!(money_sum("0.005,0.005"), Some(0.01));
        assert_eq!(money_sum("1.005"), Some(1.005));
        // Huge finite values still add up when cents would overflow.
        assert_eq!(money_sum("1e17,1e17"), Some(1e17 + 1e17));
    }

    #[test]
    fn split_and_allocate_preserve_the_total() {
        for n in 1..=64 {
            let text = money_split(123.45, n);
            let parts: Vec<&str> = text.split('|').collect();
            assert_eq!(parts.len() as i64, n);
            let total: f64 = parts.iter().map(|p| p.parse::<f64>().unwrap_or(0.0)).sum();
            assert!((total - 123.45).abs() < 1e-9, "n={n}: {total}");
        }
        let text = money_allocate(10.00, "1,2,3,4");
        let total: f64 = text
            .split('|')
            .map(|p| p.parse::<f64>().unwrap_or(0.0))
            .sum();
        assert!((total - 10.00).abs() < 1e-9, "{text}");
    }

    #[test]
    fn sql_accepts_coerced_argument_types() -> rusqlite::Result<()> {
        let db = setup()?;
        let got: String = db.query_row("SELECT money_fmt('1234.56', 'USD')", [], |r| r.get(0))?;
        assert_eq!(got, "$1,234.56");
        let got: String = db.query_row("SELECT money_symbol(840)", [], |r| r.get(0))?;
        assert_eq!(got, "840");
        let got: f64 = db.query_row("SELECT money_round('1.005', '2')", [], |r| r.get(0))?;
        assert_eq!(got, 1.01);
        let got: i64 = db.query_row("SELECT money_compare('1.00', '1.01')", [], |r| r.get(0))?;
        assert_eq!(got, -1);
        let got: i64 = db.query_row("SELECT money_sum('1.00,oops') IS NULL", [], |r| r.get(0))?;
        assert_eq!(got, 1);
        // Every registered function is reachable from SQL.
        let got: String = db.query_row("SELECT money_split(10.00, 3)", [], |r| r.get(0))?;
        assert_eq!(got, "3.34|3.33|3.33");
        let got: String =
            db.query_row("SELECT money_allocate(10.00, '3,2,1')", [], |r| r.get(0))?;
        assert_eq!(got, "5.01|3.33|1.66");
        let got: f64 = db.query_row("SELECT money_abs(-2.5)", [], |r| r.get(0))?;
        assert_eq!(got, 2.5);
        let got: i64 = db.query_row("SELECT money_to_cents(1.005)", [], |r| r.get(0))?;
        assert_eq!(got, 101);
        let got: f64 = db.query_row("SELECT money_from_cents(101)", [], |r| r.get(0))?;
        assert_eq!(got, 1.01);
        // NULL arguments produce a clean SQL error, never a panic.
        let got: rusqlite::Result<String> =
            db.query_row("SELECT money_fmt(NULL, 'USD')", [], |r| r.get(0));
        assert!(got.is_err());
        Ok(())
    }
}

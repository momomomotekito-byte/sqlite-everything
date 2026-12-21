//! High-precision decimal arithmetic on exact fixed-point values.
//!
//! Each value is parsed into an `i128` mantissa plus a decimal scale
//! (`mantissa / 10^scale`), which supports up to 38 significant digits and an
//! arbitrary scale (bounded by `MAX_SCALE` to keep allocations sane). This is
//! more precise than the existing `dec_*` helpers in `mathf`: arithmetic is
//! exact while the result fits in i128, rounding is exact
//! half-away-from-zero, and comparison never loses digits.
//!
//! Conventions:
//! - A literal is an optional sign, digits, at most one dot and an optional
//!   `e`/`E` exponent (`-1.25e-3`). Surrounding whitespace is ignored.
//! - `decimal_parse` returns the canonical form: leading zeros removed, the
//!   exponent expanded, trailing fraction zeros dropped and zero rendered as
//!   `0`. Trailing zeros of the integer part are significant and kept.
//! - `decimal_add` / `decimal_sub` align both operands to the larger scale
//!   and `decimal_mul` uses the sum of both scales. Their results keep that
//!   scale, so `1.50 + 0.50 = 2.00`, like SQL DECIMAL or Python's `decimal`.
//! - `decimal_div` and `decimal_round` render exactly the requested number of
//!   fraction digits; ties round away from zero.
//! - `decimal_mod` is the truncating remainder at the common scale; its sign
//!   follows the dividend, like SQL `%`.
//! - `decimal_to_int` truncates toward zero.
//! - `decimal_scale` is the number of fraction digits and
//!   `decimal_precision` the number of significant digits of the mantissa
//!   (`1.500` -> 4).
//! - NULL arguments, invalid literals, division by zero, scales outside
//!   `0..=MAX_SCALE` and results outside the i128 range yield SQL NULL.
//!   No input can panic.

use crate::util::{flags, int, s};
use rusqlite::functions::Context;
use std::cmp::Ordering;

/// Largest scale accepted from literals and scale arguments.
const MAX_SCALE: u32 = 10_000;

/// An exact decimal value: `mantissa / 10^scale`.
#[derive(Clone, Copy, Debug)]
struct Decimal {
    mantissa: i128,
    scale: u32,
}

/// Registers every `decimal_*` scalar function on `db`.
pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("decimal_parse", 1, flags(), |ctx| {
        Ok(parse_arg(ctx, 0).map(|d| d.canonical()))
    })?;
    db.create_scalar_function("decimal_add", 2, flags(), |ctx| {
        Ok(apply_binary(ctx, Decimal::add))
    })?;
    db.create_scalar_function("decimal_sub", 2, flags(), |ctx| {
        Ok(apply_binary(ctx, Decimal::sub))
    })?;
    db.create_scalar_function("decimal_mul", 2, flags(), |ctx| {
        Ok(apply_binary(ctx, Decimal::mul))
    })?;
    db.create_scalar_function("decimal_div", 3, flags(), |ctx| {
        let a = parse_arg(ctx, 0);
        let b = parse_arg(ctx, 1);
        let scale = scale_arg(ctx, 2);
        Ok(match (a, b, scale) {
            (Some(a), Some(b), Some(scale)) => a.div(&b, scale).map(|d| d.render()),
            _ => None,
        })
    })?;
    db.create_scalar_function("decimal_mod", 2, flags(), |ctx| {
        Ok(apply_binary(ctx, Decimal::rem))
    })?;
    db.create_scalar_function("decimal_cmp", 2, flags(), |ctx| {
        Ok(match (parse_arg(ctx, 0), parse_arg(ctx, 1)) {
            (Some(a), Some(b)) => Some(a.compare(&b)),
            _ => None,
        })
    })?;
    db.create_scalar_function("decimal_round", 2, flags(), |ctx| {
        Ok(match (parse_arg(ctx, 0), scale_arg(ctx, 1)) {
            (Some(a), Some(scale)) => a.round_to(scale).map(|d| d.render()),
            _ => None,
        })
    })?;
    db.create_scalar_function("decimal_abs", 1, flags(), |ctx| {
        Ok(parse_arg(ctx, 0).and_then(|d| d.abs()).map(|d| d.render()))
    })?;
    db.create_scalar_function("decimal_neg", 1, flags(), |ctx| {
        Ok(parse_arg(ctx, 0).and_then(|d| d.neg()).map(|d| d.render()))
    })?;
    db.create_scalar_function("decimal_to_int", 1, flags(), |ctx| {
        Ok(parse_arg(ctx, 0).and_then(|d| d.to_int()))
    })?;
    db.create_scalar_function("decimal_scale", 1, flags(), |ctx| {
        Ok(parse_arg(ctx, 0).map(|d| i64::from(d.scale)))
    })?;
    db.create_scalar_function("decimal_precision", 1, flags(), |ctx| {
        Ok(parse_arg(ctx, 0).map(|d| d.precision()))
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Argument readers
//
// Every reader degrades a NULL, a wrong storage class or an out-of-range value
// to `None`, which the enclosing function turns into SQL NULL. Nothing errors
// out and nothing panics.
// ---------------------------------------------------------------------------

/// TEXT argument; NULL or a non-text value becomes `None`.
fn text_arg(ctx: &Context<'_>, i: usize) -> Option<String> {
    s(ctx, i).ok()
}

/// INTEGER argument; NULL or a non-integer value becomes `None`.
fn int_arg(ctx: &Context<'_>, i: usize) -> Option<i64> {
    int(ctx, i).ok()
}

/// Non-negative scale argument no larger than `MAX_SCALE`.
fn scale_arg(ctx: &Context<'_>, i: usize) -> Option<u32> {
    let v = int_arg(ctx, i)?;
    if (0..=i64::from(MAX_SCALE)).contains(&v) {
        u32::try_from(v).ok()
    } else {
        None
    }
}

/// Parsed decimal argument, or `None` when it is missing or invalid.
fn parse_arg(ctx: &Context<'_>, i: usize) -> Option<Decimal> {
    text_arg(ctx, i).and_then(|t| Decimal::parse(&t))
}

/// Run a binary decimal operation on the first two arguments.
fn apply_binary(
    ctx: &Context<'_>,
    op: fn(&Decimal, &Decimal) -> Option<Decimal>,
) -> Option<String> {
    let a = parse_arg(ctx, 0)?;
    let b = parse_arg(ctx, 1)?;
    op(&a, &b).map(|d| d.render())
}

// ---------------------------------------------------------------------------
// Decimal core
// ---------------------------------------------------------------------------

impl Decimal {
    /// Parse a decimal literal exactly. Returns `None` for malformed input or
    /// a mantissa/scale that does not fit the fixed-point representation.
    fn parse(input: &str) -> Option<Self> {
        let t = input.trim().as_bytes();
        let (negative, t) = match t.split_first() {
            Some((&b'-', rest)) => (true, rest),
            Some((&b'+', rest)) => (false, rest),
            _ => (false, t),
        };
        if t.is_empty() {
            return None;
        }

        // One pass over the bytes (no Vec of chars): digits are collected 19
        // at a time in a u64 so the u128 overflow checks run once per chunk,
        // the dot position gives the scale and an optional exponent shifts it.
        let mut mantissa: u128 = 0;
        let mut pending: u64 = 0;
        let mut pending_digits: u32 = 0;
        let mut dot_pos: Option<usize> = None;
        let mut exp_pos: Option<usize> = None;
        let mut exp: i64 = 0;
        let mut exp_negative = false;
        let mut exp_sign_seen = false;
        let mut exp_digits = 0usize;
        let mut seen_digit = false;

        for (idx, &c) in t.iter().enumerate() {
            if exp_pos.is_some() {
                match c {
                    b'0'..=b'9' => {
                        exp_digits += 1;
                        exp = exp.saturating_mul(10).saturating_add(i64::from(c - b'0'));
                    }
                    b'-' if exp_digits == 0 && !exp_sign_seen => {
                        exp_sign_seen = true;
                        exp_negative = true;
                    }
                    b'+' if exp_digits == 0 && !exp_sign_seen => {
                        exp_sign_seen = true;
                    }
                    _ => return None,
                }
            } else {
                match c {
                    b'0'..=b'9' => {
                        seen_digit = true;
                        pending = pending * 10 + u64::from(c - b'0');
                        pending_digits += 1;
                        if pending_digits == 19 {
                            mantissa = mantissa
                                .checked_mul(TEN19)?
                                .checked_add(u128::from(pending))?;
                            pending = 0;
                            pending_digits = 0;
                        }
                    }
                    b'.' if dot_pos.is_none() => dot_pos = Some(idx),
                    b'e' | b'E' => exp_pos = Some(idx),
                    _ => return None,
                }
            }
        }

        if !seen_digit || (exp_pos.is_some() && exp_digits == 0) {
            return None;
        }
        // Every byte between the dot and the exponent is a digit (anything
        // else was rejected above), so the fraction length is a subtraction.
        let frac_digits = match dot_pos {
            Some(p) => {
                let end = match exp_pos {
                    Some(e) => e,
                    None => t.len(),
                };
                match u32::try_from(end.saturating_sub(p + 1)) {
                    Ok(v) => v,
                    Err(_) => u32::MAX,
                }
            }
            None => 0,
        };
        // Fold the last, incomplete chunk.
        if pending_digits > 0 {
            let p = pow10(pending_digits)?;
            mantissa = mantissa
                .checked_mul(p as u128)?
                .checked_add(u128::from(pending))?;
        }
        let exp = if exp_negative { -exp } else { exp };

        // u128 accumulation is exact, and checking the range here (before the
        // exponent is folded in) accepts exactly the literals the previous
        // i128-by-i128 accumulation accepted.
        let mut mantissa = match i128::try_from(mantissa) {
            Ok(v) => v,
            Err(_) => return None,
        };
        let mut scale = frac_digits;

        // Fold the exponent into the scale, keeping the value unchanged.
        if exp >= 0 {
            let shift = match u32::try_from(exp) {
                Ok(v) => v,
                Err(_) => u32::MAX,
            };
            if scale >= shift {
                scale -= shift;
            } else {
                let diff = shift - scale;
                if mantissa != 0 {
                    mantissa = mantissa.checked_mul(pow10(diff)?)?;
                }
                scale = 0;
            }
        } else {
            let shift = match u32::try_from(exp.unsigned_abs()) {
                Ok(v) => v,
                Err(_) => u32::MAX,
            };
            scale = scale.saturating_add(shift);
        }

        if scale > MAX_SCALE {
            return None;
        }
        let mantissa = if negative {
            mantissa.checked_neg()?
        } else {
            mantissa
        };
        Some(Decimal { mantissa, scale })
    }

    /// Canonical text form: no leading zeros, exponent expanded and no
    /// trailing fraction zeros. Zero always renders as `0`.
    fn canonical(&self) -> String {
        let negative = self.mantissa < 0;
        let mut buf = [0u8; DIGITS_MAX];
        let digits = dec_digits(&mut buf, self.mantissa.unsigned_abs());
        if self.mantissa == 0 {
            return render_digits(digits, 0, negative);
        }
        let mut zeros = 0usize;
        for &d in digits.iter().rev() {
            if d != b'0' {
                break;
            }
            zeros += 1;
        }
        // Dividing by 10^strip only removes trailing zeros, so the shortened
        // digit slice *is* the shortened mantissa: render it directly.
        let strip = zeros.min(self.scale as usize);
        render_digits(
            &digits[..digits.len() - strip],
            self.scale - strip as u32,
            negative,
        )
    }

    /// Text form with exactly `self.scale` fraction digits.
    fn render(&self) -> String {
        render_scaled(self.mantissa, self.scale)
    }

    fn add(&self, other: &Self) -> Option<Self> {
        let (a, b, scale) = align(self, other)?;
        a.checked_add(b).map(|m| Self { mantissa: m, scale })
    }

    fn sub(&self, other: &Self) -> Option<Self> {
        let (a, b, scale) = align(self, other)?;
        a.checked_sub(b).map(|m| Self { mantissa: m, scale })
    }

    fn mul(&self, other: &Self) -> Option<Self> {
        let scale = self.scale.checked_add(other.scale)?;
        if scale > MAX_SCALE {
            return None;
        }
        self.mantissa
            .checked_mul(other.mantissa)
            .map(|m| Self { mantissa: m, scale })
    }

    /// Divide by `divisor` and round to `scale` fraction digits, ties away
    /// from zero. Returns `None` for a zero divisor or when an intermediate
    /// value does not fit i128.
    fn div(&self, divisor: &Self, scale: u32) -> Option<Self> {
        if divisor.mantissa == 0 {
            return None;
        }
        if self.mantissa == 0 {
            return Some(Self { mantissa: 0, scale });
        }
        // value = x / y * 10^(scale + scale_y - scale_x); shift the side that
        // needs the smaller factor to keep the i128 operands small.
        let exp = i128::from(scale) - i128::from(self.scale) + i128::from(divisor.scale);
        let (mut numer, mut denom) = if exp >= 0 {
            let p = pow10(u32::try_from(exp).ok()?)?;
            (self.mantissa.checked_mul(p)?, divisor.mantissa)
        } else {
            let p = pow10(u32::try_from(exp.unsigned_abs()).ok()?)?;
            (self.mantissa, divisor.mantissa.checked_mul(p)?)
        };
        if denom < 0 {
            numer = numer.checked_neg()?;
            denom = denom.checked_neg()?;
        }
        if denom == 0 {
            return None;
        }
        Some(Self {
            mantissa: div_round(numer, denom),
            scale,
        })
    }

    /// Truncating remainder at the common scale: `self % other`. The sign
    /// follows the dividend (like SQL `%`); a zero divisor yields `None`.
    fn rem(&self, other: &Self) -> Option<Self> {
        if other.mantissa == 0 {
            return None;
        }
        let (a, b, scale) = align(self, other)?;
        // Normalise the divisor so `a % b` cannot hit the i128::MIN / -1
        // overflow case.
        let b = if b < 0 { b.checked_neg()? } else { b };
        if b == 0 {
            return None;
        }
        Some(Self {
            mantissa: a % b,
            scale,
        })
    }

    /// Round to `scale` fraction digits, ties away from zero.
    fn round_to(&self, scale: u32) -> Option<Self> {
        let mantissa = rescale(self.mantissa, self.scale, scale)?;
        Some(Self { mantissa, scale })
    }

    fn abs(&self) -> Option<Self> {
        self.mantissa.checked_abs().map(|m| Self {
            mantissa: m,
            scale: self.scale,
        })
    }

    fn neg(&self) -> Option<Self> {
        self.mantissa.checked_neg().map(|m| Self {
            mantissa: m,
            scale: self.scale,
        })
    }

    /// Truncate toward zero, or `None` when the result does not fit i64.
    fn to_int(&self) -> Option<i64> {
        let value = if self.scale == 0 {
            self.mantissa
        } else {
            match pow10(self.scale) {
                Some(p) => self.mantissa / p,
                // 10^scale exceeds |mantissa|, so truncation yields zero.
                None => 0,
            }
        };
        i64::try_from(value).ok()
    }

    /// Number of significant digits of the mantissa (zero counts as one).
    fn precision(&self) -> i64 {
        let mut buf = [0u8; DIGITS_MAX];
        let digits = dec_digits(&mut buf, self.mantissa.unsigned_abs()).len();
        match i64::try_from(digits) {
            Ok(v) => v,
            Err(_) => i64::MAX,
        }
    }

    /// Compare two values numerically, returning -1, 0 or 1.
    fn compare(&self, other: &Self) -> i64 {
        let sa = self.mantissa.signum();
        let sb = other.mantissa.signum();
        if sa != sb {
            return if sa < sb { -1 } else { 1 };
        }
        if sa == 0 {
            return 0;
        }
        let ord = cmp_abs(self, other);
        let ord = if sa < 0 { ord.reverse() } else { ord };
        match ord {
            Ordering::Less => -1,
            Ordering::Equal => 0,
            Ordering::Greater => 1,
        }
    }
}

// ---------------------------------------------------------------------------
// Fixed-point helpers
// ---------------------------------------------------------------------------

/// Number of decimal digits of the largest u128 value.
const DIGITS_MAX: usize = 39;

/// `10^0 ..= 10^38`: every power of ten that fits in an i128, computed at
/// compile time so scale alignment is an O(1) table lookup instead of a
/// repeated-multiplication loop.
const POW10: [i128; 39] = {
    let mut table = [1i128; 39];
    let mut i = 1;
    while i < table.len() {
        table[i] = table[i - 1] * 10;
        i += 1;
    }
    table
};

/// `10^exp`, or `None` when it does not fit i128.
fn pow10(exp: u32) -> Option<i128> {
    POW10.get(exp as usize).copied()
}

/// `10^19`, the largest power of ten that fits u64.
const TEN19: u128 = 10_000_000_000_000_000_000;

/// Write the decimal digits of `v` right-aligned into `buf` and return them.
/// Allocation-free: `v == 0` yields `b"0"` and there are never leading zeros.
///
/// 19-digit chunks are peeled off with u128 division (at most two of those
/// for any u128) and each chunk is expanded with cheap u64 division.
fn dec_digits(buf: &mut [u8; DIGITS_MAX], mut v: u128) -> &[u8] {
    let mut i = DIGITS_MAX;
    while v >= TEN19 {
        let q = v / TEN19;
        let mut chunk = (v - q * TEN19) as u64;
        v = q;
        i -= 19;
        for k in (0..19).rev() {
            buf[i + k] = b'0' + (chunk % 10) as u8;
            chunk /= 10;
        }
    }
    let mut chunk = v as u64;
    loop {
        i -= 1;
        buf[i] = b'0' + (chunk % 10) as u8;
        chunk /= 10;
        if chunk == 0 {
            break;
        }
    }
    &buf[i..]
}

/// `n / d` rounded half away from zero; `d` must be positive.
fn div_round(n: i128, d: i128) -> i128 {
    let q = n / d;
    // Recover the remainder from the quotient: a single division (a separate
    // `n % d` is not guaranteed to be fused into the same operation).
    let r = n - q * d;
    // |r| * 2 >= d means the discarded part is at least half a unit.
    if r.unsigned_abs().saturating_mul(2) >= d.unsigned_abs() {
        if n >= 0 {
            q.saturating_add(1)
        } else {
            q.saturating_sub(1)
        }
    } else {
        q
    }
}

/// Rescale `mantissa / 10^from` to `to` fraction digits, rounding half away
/// from zero when digits are dropped.
fn rescale(mantissa: i128, from: u32, to: u32) -> Option<i128> {
    if to == from {
        return Some(mantissa);
    }
    if mantissa == 0 {
        return Some(0);
    }
    if to > from {
        mantissa.checked_mul(pow10(to - from)?)
    } else {
        match pow10(from - to) {
            Some(p) => Some(div_round(mantissa, p)),
            // 10^diff > i128::MAX >= |mantissa|, so the value rounds to zero.
            None => Some(0),
        }
    }
}

/// Bring both operands to a common scale.
fn align(a: &Decimal, b: &Decimal) -> Option<(i128, i128, u32)> {
    let scale = a.scale.max(b.scale);
    Some((
        rescale(a.mantissa, a.scale, scale)?,
        rescale(b.mantissa, b.scale, scale)?,
        scale,
    ))
}

/// Render `mantissa / 10^scale` with exactly `scale` fraction digits.
fn render_scaled(mantissa: i128, scale: u32) -> String {
    let negative = mantissa < 0;
    let mut buf = [0u8; DIGITS_MAX];
    let digits = dec_digits(&mut buf, mantissa.unsigned_abs());
    render_digits(digits, scale, negative)
}

/// Render already-extracted decimal `digits` with `scale` fraction digits.
fn render_digits(digits: &[u8], scale: u32, negative: bool) -> String {
    let scale = scale as usize;
    let capacity = usize::from(negative) + digits.len().max(scale.saturating_add(1)) + 1;
    let mut out: Vec<u8> = Vec::with_capacity(capacity);
    if negative {
        out.push(b'-');
    }
    if scale == 0 {
        out.extend_from_slice(digits);
    } else if digits.len() <= scale {
        out.extend_from_slice(b"0.");
        out.resize(out.len() + (scale - digits.len()), b'0');
        out.extend_from_slice(digits);
    } else {
        let split = digits.len() - scale;
        out.extend_from_slice(&digits[..split]);
        out.push(b'.');
        out.extend_from_slice(&digits[split..]);
    }
    // The bytes are a sign, digits and a dot, so the conversion cannot fail;
    // fall back lossily instead of panicking just in case.
    match String::from_utf8(out) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    }
}

/// Compare absolute values without rescaling: first by the number of integer
/// digits, then digit by digit with implicit trailing zeros.
fn cmp_abs(a: &Decimal, b: &Decimal) -> Ordering {
    let mut buf_a = [0u8; DIGITS_MAX];
    let mut buf_b = [0u8; DIGITS_MAX];
    let da = dec_digits(&mut buf_a, a.mantissa.unsigned_abs());
    let db = dec_digits(&mut buf_b, b.mantissa.unsigned_abs());
    let ia = da.len() as i64 - i64::from(a.scale);
    let ib = db.len() as i64 - i64::from(b.scale);
    match ia.cmp(&ib) {
        Ordering::Equal => {
            let max = da.len().max(db.len());
            for i in 0..max {
                let ca = match da.get(i) {
                    Some(&c) => c,
                    None => b'0',
                };
                let cb = match db.get(i) {
                    Some(&c) => c,
                    None => b'0',
                };
                match ca.cmp(&cb) {
                    Ordering::Equal => {}
                    other => return other,
                }
            }
            Ordering::Equal
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::register;

    fn setup() -> rusqlite::Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    fn text(db: &Connection, sql: &str) -> rusqlite::Result<Option<String>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn int(db: &Connection, sql: &str) -> rusqlite::Result<Option<i64>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    #[test]
    fn parse_normalizes_literals() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT decimal_parse('001.2300')")?,
            Some("1.23".into())
        );
        assert_eq!(
            text(&db, "SELECT decimal_parse('1.2300e2')")?,
            Some("123".into())
        );
        assert_eq!(
            text(&db, "SELECT decimal_parse('1e3')")?,
            Some("1000".into())
        );
        assert_eq!(
            text(&db, "SELECT decimal_parse('-1.2500e-2')")?,
            Some("-0.0125".into())
        );
        assert_eq!(
            text(&db, "SELECT decimal_parse('0.000')")?,
            Some("0".into())
        );
        assert_eq!(text(&db, "SELECT decimal_parse('-0.0')")?, Some("0".into()));
        // Integer trailing zeros are significant and kept.
        assert_eq!(
            text(&db, "SELECT decimal_parse('1200')")?,
            Some("1200".into())
        );
        for bad in ["''", "'abc'", "'1.2.3'", "'1e'", "'-'", "'.'", "NULL"] {
            let sql = format!("SELECT decimal_parse({bad})");
            assert_eq!(text(&db, &sql)?, None, "{bad} should be NULL");
        }
        Ok(())
    }

    #[test]
    fn arithmetic_is_exact_and_keeps_the_natural_scale() -> rusqlite::Result<()> {
        let db = setup()?;
        // 0.1 + 0.2 is exactly 0.3, unlike binary floating point.
        assert_eq!(
            text(&db, "SELECT decimal_add('0.1', '0.2')")?,
            Some("0.3".into())
        );
        assert_eq!(
            text(&db, "SELECT decimal_add('1.50', '0.50')")?,
            Some("2.00".into())
        );
        assert_eq!(
            text(&db, "SELECT decimal_sub('1', '1.5')")?,
            Some("-0.5".into())
        );
        assert_eq!(
            text(&db, "SELECT decimal_sub('2.00', '0.25')")?,
            Some("1.75".into())
        );
        assert_eq!(
            text(&db, "SELECT decimal_mul('1.5', '2')")?,
            Some("3.0".into())
        );
        assert_eq!(
            text(&db, "SELECT decimal_mul('0.10', '0.10')")?,
            Some("0.0100".into())
        );

        // 38 nines + 1 = 10^38, the largest power of ten that fits in i128.
        let nines = "9".repeat(38);
        let sql = format!("SELECT decimal_add('{nines}', '1')");
        assert_eq!(text(&db, &sql)?, Some(format!("1{}", "0".repeat(38))));

        // Out-of-range results become NULL instead of wrapping.
        assert_eq!(text(&db, "SELECT decimal_mul('1e38', '10')")?, None);
        assert_eq!(text(&db, "SELECT decimal_add('1e38', '1e38')")?, None);
        Ok(())
    }

    #[test]
    fn division_and_rounding_are_exact_at_the_requested_scale() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT decimal_div('1', '3', 5)")?,
            Some("0.33333".into())
        );
        assert_eq!(
            text(&db, "SELECT decimal_div('2', '3', 0)")?,
            Some("1".into())
        );
        assert_eq!(
            text(&db, "SELECT decimal_div('-2', '3', 2)")?,
            Some("-0.67".into())
        );
        assert_eq!(
            text(&db, "SELECT decimal_div('1', '8', 3)")?,
            Some("0.125".into())
        );
        assert_eq!(
            text(&db, "SELECT decimal_div('1e3', '4', 2)")?,
            Some("250.00".into())
        );
        assert_eq!(text(&db, "SELECT decimal_div('1', '0', 2)")?, None);
        assert_eq!(text(&db, "SELECT decimal_div('1', '0.000', 2)")?, None);
        assert_eq!(text(&db, "SELECT decimal_div('1', '3', -1)")?, None);
        assert_eq!(text(&db, "SELECT decimal_div('1', '3', 10001)")?, None);

        assert_eq!(
            text(&db, "SELECT decimal_round('2.5', 0)")?,
            Some("3".into())
        );
        assert_eq!(
            text(&db, "SELECT decimal_round('-2.5', 0)")?,
            Some("-3".into())
        );
        assert_eq!(
            text(&db, "SELECT decimal_round('1.005', 2)")?,
            Some("1.01".into())
        );
        assert_eq!(
            text(&db, "SELECT decimal_round('1.2345', 2)")?,
            Some("1.23".into())
        );
        assert_eq!(
            text(&db, "SELECT decimal_round('123.456', 1)")?,
            Some("123.5".into())
        );
        Ok(())
    }

    #[test]
    fn comparison_and_inspection_never_lose_digits() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(int(&db, "SELECT decimal_cmp('1.5', '1.50')")?, Some(0));
        assert_eq!(int(&db, "SELECT decimal_cmp('1.5', '1.51')")?, Some(-1));
        assert_eq!(int(&db, "SELECT decimal_cmp('-2', '1')")?, Some(-1));
        assert_eq!(int(&db, "SELECT decimal_cmp('1e2', '99.9')")?, Some(1));
        assert_eq!(int(&db, "SELECT decimal_cmp('0.001', '1e-3')")?, Some(0));
        assert_eq!(
            int(
                &db,
                "SELECT decimal_cmp('12345678901234567890123456789012345678', \
                 '12345678901234567890123456789012345679')"
            )?,
            Some(-1)
        );

        assert_eq!(
            text(&db, "SELECT decimal_abs('-1.50')")?,
            Some("1.50".into())
        );
        assert_eq!(
            text(&db, "SELECT decimal_neg('1.50')")?,
            Some("-1.50".into())
        );
        assert_eq!(
            text(&db, "SELECT decimal_neg('0.00')")?,
            Some("0.00".into())
        );

        assert_eq!(int(&db, "SELECT decimal_to_int('12.9')")?, Some(12));
        assert_eq!(int(&db, "SELECT decimal_to_int('-12.9')")?, Some(-12));
        assert_eq!(
            int(&db, "SELECT decimal_to_int('9223372036854775807')")?,
            Some(i64::MAX)
        );
        assert_eq!(int(&db, "SELECT decimal_to_int('1e30')")?, None);

        assert_eq!(int(&db, "SELECT decimal_scale('1.500')")?, Some(3));
        assert_eq!(int(&db, "SELECT decimal_precision('1.500')")?, Some(4));
        assert_eq!(int(&db, "SELECT decimal_scale('0.0012')")?, Some(4));
        assert_eq!(int(&db, "SELECT decimal_precision('0.0012')")?, Some(2));
        assert_eq!(int(&db, "SELECT decimal_scale('0')")?, Some(0));
        assert_eq!(int(&db, "SELECT decimal_precision('0')")?, Some(1));
        Ok(())
    }

    #[test]
    fn arbitrary_scale_and_overflow_handling() -> rusqlite::Result<()> {
        let db = setup()?;
        // 40 fraction digits are fine (the old dec_* helpers capped at 12).
        assert_eq!(
            text(&db, "SELECT decimal_parse('1e-40')")?,
            Some(format!("0.{}1", "0".repeat(39)))
        );
        assert_eq!(int(&db, "SELECT decimal_scale('1e-40')")?, Some(40));
        assert_eq!(int(&db, "SELECT decimal_precision('1e-40')")?, Some(1));
        assert_eq!(
            text(&db, "SELECT decimal_add('1e-40', '1e-40')")?,
            Some(format!("0.{}2", "0".repeat(39)))
        );
        assert_eq!(
            text(&db, "SELECT decimal_div('1e-30', '4', 40)")?,
            Some(format!("0.{}2500000000", "0".repeat(30)))
        );

        // Aligning 1 and 1e-40 would need 10^40, beyond i128 -> NULL.
        assert_eq!(text(&db, "SELECT decimal_add('1', '1e-40')")?, None);
        // Scales above MAX_SCALE are rejected instead of allocating forever.
        assert_eq!(text(&db, "SELECT decimal_parse('1e-10001')")?, None);
        Ok(())
    }

    #[test]
    fn modulo_is_exact_and_truncating() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT decimal_mod('10.5', '3')")?,
            Some("1.5".into())
        );
        assert_eq!(
            text(&db, "SELECT decimal_mod('-10.5', '3')")?,
            Some("-1.5".into())
        );
        assert_eq!(
            text(&db, "SELECT decimal_mod('10.5', '-3')")?,
            Some("1.5".into())
        );
        assert_eq!(
            text(&db, "SELECT decimal_mod('1.00', '0.25')")?,
            Some("0.00".into())
        );
        assert_eq!(
            text(&db, "SELECT decimal_mod('1e3', '0.7')")?,
            Some("0.4".into())
        );
        assert_eq!(text(&db, "SELECT decimal_mod('1', '0')")?, None);
        assert_eq!(text(&db, "SELECT decimal_mod('1', '0.000')")?, None);
        Ok(())
    }

    #[test]
    fn literal_edges_and_i128_bounds() -> rusqlite::Result<()> {
        let db = setup()?;
        // Sign, dot, leading-zero and whitespace variants.
        assert_eq!(
            text(&db, "SELECT decimal_parse('  +000.0100e2  ')")?,
            Some("1".into())
        );
        assert_eq!(text(&db, "SELECT decimal_parse('1.')")?, Some("1".into()));
        assert_eq!(text(&db, "SELECT decimal_parse('.5')")?, Some("0.5".into()));
        assert_eq!(text(&db, "SELECT decimal_parse('1e-0')")?, Some("1".into()));
        assert_eq!(
            text(&db, "SELECT decimal_parse('1E+2')")?,
            Some("100".into())
        );

        // i128 boundary: the largest mantissa parses, one more is rejected.
        let max = "170141183460469231731687303715884105727";
        assert_eq!(
            text(&db, &format!("SELECT decimal_parse('{max}')"))?,
            Some(max.into())
        );
        assert_eq!(
            int(&db, &format!("SELECT decimal_precision('{max}')"))?,
            Some(39)
        );
        assert_eq!(
            text(
                &db,
                "SELECT decimal_parse('170141183460469231731687303715884105728')"
            )?,
            None
        );
        assert_eq!(
            text(&db, &format!("SELECT decimal_parse('-{max}')"))?,
            Some(format!("-{max}"))
        );
        // Arithmetic at the boundary overflows to NULL instead of wrapping.
        assert_eq!(
            text(&db, &format!("SELECT decimal_add('{max}', '0')"))?,
            Some(max.into())
        );
        assert_eq!(
            text(&db, &format!("SELECT decimal_add('{max}', '1')"))?,
            None
        );

        // MAX_SCALE is the inclusive limit for the scale.
        assert_eq!(
            text(&db, "SELECT decimal_parse('1e-10000')")?,
            Some(format!("0.{}1", "0".repeat(9999)))
        );
        assert_eq!(text(&db, "SELECT decimal_parse('1e-10001')")?, None);
        assert_eq!(text(&db, "SELECT decimal_parse('0e-10001')")?, None);
        Ok(())
    }

    #[test]
    fn division_ties_round_away_from_zero() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT decimal_div('1', '8', 2)")?,
            Some("0.13".into())
        );
        assert_eq!(
            text(&db, "SELECT decimal_div('-1', '8', 2)")?,
            Some("-0.13".into())
        );
        assert_eq!(
            text(&db, "SELECT decimal_div('1', '2', 0)")?,
            Some("1".into())
        );
        assert_eq!(
            text(&db, "SELECT decimal_div('-1', '2', 0)")?,
            Some("-1".into())
        );
        Ok(())
    }
}

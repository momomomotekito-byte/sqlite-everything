//! Decimal-string arithmetic and integer helpers.
//!
//! Decimal inputs are parsed into an `i128` mantissa plus a decimal scale, so
//! arithmetic is exact up to the i128 range and then saturates instead of
//! panicking. When the requested output scale is coarser than the exact
//! result, values are rounded half away from zero. Invalid decimal literals,
//! division by zero and out-of-domain integer arguments return SQL NULL, and
//! every function propagates NULL inputs.
//!
//! Parsing and formatting work directly on the integer mantissa (no
//! intermediate strings or per-digit allocations), and primality testing uses
//! a deterministic Miller-Rabin test rather than trial division to `sqrt(n)`.

use crate::util::{err, flags};
use rusqlite::{functions::Context, types::ValueRef, Connection, Result};

/// Largest decimal scale kept while parsing. Beyond this the mantissa is
/// rounded so later `pow10` rescalings stay inside the i128 range.
const MAX_DEC_SCALE: usize = 38;

/// `10^0 ..= 10^38`, i.e. every power of ten that fits in `i128`.
static POW10: [i128; 39] = [
    1,
    10,
    100,
    1_000,
    10_000,
    100_000,
    1_000_000,
    10_000_000,
    100_000_000,
    1_000_000_000,
    10_000_000_000,
    100_000_000_000,
    1_000_000_000_000,
    10_000_000_000_000,
    100_000_000_000_000,
    1_000_000_000_000_000,
    10_000_000_000_000_000,
    100_000_000_000_000_000,
    1_000_000_000_000_000_000,
    10_000_000_000_000_000_000,
    100_000_000_000_000_000_000,
    1_000_000_000_000_000_000_000,
    10_000_000_000_000_000_000_000,
    100_000_000_000_000_000_000_000,
    1_000_000_000_000_000_000_000_000,
    10_000_000_000_000_000_000_000_000,
    100_000_000_000_000_000_000_000_000,
    1_000_000_000_000_000_000_000_000_000,
    10_000_000_000_000_000_000_000_000_000,
    100_000_000_000_000_000_000_000_000_000,
    1_000_000_000_000_000_000_000_000_000_000,
    10_000_000_000_000_000_000_000_000_000_000,
    100_000_000_000_000_000_000_000_000_000_000,
    1_000_000_000_000_000_000_000_000_000_000_000,
    10_000_000_000_000_000_000_000_000_000_000_000,
    100_000_000_000_000_000_000_000_000_000_000_000,
    1_000_000_000_000_000_000_000_000_000_000_000_000,
    10_000_000_000_000_000_000_000_000_000_000_000_000,
    100_000_000_000_000_000_000_000_000_000_000_000_000,
];

/// Registers every mathf scalar function on `db`.
pub fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function("dec_round", 2, flags(), |ctx| {
        match (num_arg(ctx, 0)?, scale_arg(ctx, 1)?) {
            (Some(x), Some(scale)) => Ok(dec_round_f64(x, scale)),
            _ => Ok(None),
        }
    })?;
    db.create_scalar_function("dec_add", 3, flags(), |ctx| {
        match (text_arg(ctx, 0)?, text_arg(ctx, 1)?, scale_arg(ctx, 2)?) {
            (Some(a), Some(b), Some(scale)) => Ok(dec_add(a, b, scale)),
            _ => Ok(None),
        }
    })?;
    db.create_scalar_function("dec_sub", 3, flags(), |ctx| {
        match (text_arg(ctx, 0)?, text_arg(ctx, 1)?, scale_arg(ctx, 2)?) {
            (Some(a), Some(b), Some(scale)) => Ok(dec_sub(a, b, scale)),
            _ => Ok(None),
        }
    })?;
    db.create_scalar_function("dec_mul", 3, flags(), |ctx| {
        match (text_arg(ctx, 0)?, text_arg(ctx, 1)?, scale_arg(ctx, 2)?) {
            (Some(a), Some(b), Some(scale)) => Ok(dec_mul(a, b, scale)),
            _ => Ok(None),
        }
    })?;
    db.create_scalar_function("dec_div", 3, flags(), |ctx| {
        match (text_arg(ctx, 0)?, text_arg(ctx, 1)?, scale_arg(ctx, 2)?) {
            (Some(a), Some(b), Some(scale)) => Ok(dec_div(a, b, scale)),
            _ => Ok(None),
        }
    })?;
    db.create_scalar_function("dec_cmp", 2, flags(), |ctx| {
        match (text_arg(ctx, 0)?, text_arg(ctx, 1)?) {
            (Some(a), Some(b)) => Ok(dec_cmp(a, b)),
            _ => Ok(None),
        }
    })?;
    db.create_scalar_function("pct", 2, flags(), |ctx| {
        match (num_arg(ctx, 0)?, num_arg(ctx, 1)?) {
            (Some(part), Some(whole)) => Ok(pct_f64(part, whole)),
            _ => Ok(None),
        }
    })?;
    db.create_scalar_function("clamp", 3, flags(), |ctx| {
        match (num_arg(ctx, 0)?, num_arg(ctx, 1)?, num_arg(ctx, 2)?) {
            (Some(x), Some(lo), Some(hi)) => Ok(clamp_f64(x, lo, hi)),
            _ => Ok(None),
        }
    })?;
    db.create_scalar_function("gcd", 2, flags(), |ctx| {
        Ok(match (int_arg(ctx, 0)?, int_arg(ctx, 1)?) {
            (Some(a), Some(b)) => gcd_i64(a, b),
            _ => None,
        })
    })?;
    db.create_scalar_function("lcm", 2, flags(), |ctx| {
        Ok(match (int_arg(ctx, 0)?, int_arg(ctx, 1)?) {
            (Some(a), Some(b)) => lcm_i64(a, b),
            _ => None,
        })
    })?;
    db.create_scalar_function("is_prime", 1, flags(), |ctx| {
        Ok(int_arg(ctx, 0)?.map(|n| if is_prime(n) { 1i64 } else { 0i64 }))
    })?;
    db.create_scalar_function("factorial", 1, flags(), |ctx| {
        Ok(int_arg(ctx, 0)?.and_then(factorial))
    })?;
    db.create_scalar_function("fib", 1, flags(), |ctx| Ok(int_arg(ctx, 0)?.and_then(fib)))?;

    // Extra integer/bit helpers. None of these names collide with the
    // functions registered by math_extra (which owns the built-in-overriding
    // `sign`).
    db.create_scalar_function("safe_div", 2, flags(), |ctx| {
        match (num_arg(ctx, 0)?, num_arg(ctx, 1)?) {
            (Some(a), Some(b)) => Ok(safe_div(a, b)),
            _ => Ok(None),
        }
    })?;
    db.create_scalar_function("int_pow", 2, flags(), |ctx| {
        Ok(match (int_arg(ctx, 0)?, int_arg(ctx, 1)?) {
            (Some(base), Some(exp)) => int_pow(base, exp),
            _ => None,
        })
    })?;
    db.create_scalar_function("is_pow2", 1, flags(), |ctx| {
        Ok(int_arg(ctx, 0)?.map(|n| if is_pow2(n) { 1i64 } else { 0i64 }))
    })?;
    db.create_scalar_function("next_pow2", 1, flags(), |ctx| {
        Ok(int_arg(ctx, 0)?.and_then(next_pow2))
    })?;
    db.create_scalar_function("bit_count", 1, flags(), |ctx| {
        Ok(int_arg(ctx, 0)?.map(bit_count))
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Argument readers
//
// rusqlite 0.44 is strict about types: an INTEGER is not accepted where an
// f64 is requested and vice versa. These helpers accept either numeric
// storage class, propagate NULL, and reject everything else. Non-numeric
// arguments become SQL errors; NULL becomes SQL NULL.
// ---------------------------------------------------------------------------

fn type_name(v: ValueRef<'_>) -> &'static str {
    match v {
        ValueRef::Null => "null",
        ValueRef::Integer(_) => "integer",
        ValueRef::Real(_) => "real",
        ValueRef::Text(_) => "text",
        ValueRef::Blob(_) => "blob",
    }
}

/// TEXT argument borrowed straight from SQLite's value buffer, so decimal
/// functions do not allocate a `String` just to parse it.
fn text_arg<'a>(ctx: &'a Context<'_>, i: usize) -> Result<Option<&'a str>> {
    match ctx.get_raw(i) {
        ValueRef::Null => Ok(None),
        ValueRef::Text(bytes) => match std::str::from_utf8(bytes) {
            Ok(s) => Ok(Some(s)),
            Err(_) => Err(err("text argument is not valid UTF-8")),
        },
        v => Err(err(&format!(
            "expected a text argument, got {}",
            type_name(v)
        ))),
    }
}

fn int_arg(ctx: &Context<'_>, i: usize) -> Result<Option<i64>> {
    match ctx.get_raw(i) {
        ValueRef::Null => Ok(None),
        ValueRef::Integer(v) => Ok(Some(v)),
        // Accept REAL for callers that write e.g. 2.0; truncate toward zero.
        ValueRef::Real(f) => {
            if f.is_finite() && f >= i64::MIN as f64 && f <= i64::MAX as f64 {
                Ok(Some(f.trunc() as i64))
            } else {
                Err(err("real argument is outside the integer range"))
            }
        }
        v => Err(err(&format!(
            "expected an integer argument, got {}",
            type_name(v)
        ))),
    }
}

fn num_arg(ctx: &Context<'_>, i: usize) -> Result<Option<f64>> {
    match ctx.get_raw(i) {
        ValueRef::Null => Ok(None),
        ValueRef::Integer(v) => Ok(Some(v as f64)),
        ValueRef::Real(f) => Ok(Some(f)),
        v => Err(err(&format!(
            "expected a numeric argument, got {}",
            type_name(v)
        ))),
    }
}

/// Output scale for the decimal functions, clamped to 0..=12.
fn scale_arg(ctx: &Context<'_>, i: usize) -> Result<Option<usize>> {
    Ok(int_arg(ctx, i)?.map(|v| v.clamp(0, 12) as usize))
}

// ---------------------------------------------------------------------------
// Decimal helpers
// ---------------------------------------------------------------------------

/// `10^n`, saturating at `i128::MAX` for n beyond the table.
#[inline]
fn pow10(n: u32) -> i128 {
    match POW10.get(n as usize) {
        Some(&p) => p,
        None => i128::MAX,
    }
}

/// `n / d` rounded half away from zero. `d` must be positive.
#[inline]
fn div_round(n: i128, d: i128) -> i128 {
    if d <= 1 {
        return n;
    }
    let q = n / d;
    let r = n % d;
    // |r| * 2 >= d means the discarded part is at least half a unit.
    if r.unsigned_abs().saturating_mul(2) >= d as u128 {
        if n >= 0 {
            q.saturating_add(1)
        } else {
            q.saturating_sub(1)
        }
    } else {
        q
    }
}

/// Rescale `v / 10^from` to `to` decimal places, rounding half away from
/// zero when digits are dropped.
#[inline]
fn rescale(v: i128, from: usize, to: usize) -> i128 {
    if to == from {
        v
    } else if to > from {
        v.saturating_mul(pow10(u32::try_from(to - from).unwrap_or(u32::MAX)))
    } else {
        div_round(v, pow10(u32::try_from(from - to).unwrap_or(u32::MAX)))
    }
}

/// Parse a decimal literal into `(mantissa, scale)` such that the value is
/// `mantissa / 10^scale`.
///
/// Accepts an optional sign, at most one decimal point and an optional
/// `e`/`E` exponent (`1e3`, `1.5e-2`, ...). Returns `None` for empty input,
/// a bare sign or dot, malformed exponents, or mantissas that do not fit in
/// `i128`. The input is valid UTF-8, so scanning its bytes is enough: any
/// non-ASCII byte is rejected by the digit matches. Digits are accumulated
/// directly into the integer, with no intermediate string.
fn parse_dec(s: &str) -> Option<(i128, usize)> {
    let t = s.trim().as_bytes();
    let (neg, t) = match t.first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    if t.is_empty() {
        return None;
    }

    let mut mantissa: i128 = 0;
    let mut scale: usize = 0;
    let mut i = 0usize;
    let mut seen_digit = false;

    // Integer digits.
    while let Some(&d) = t.get(i) {
        if !d.is_ascii_digit() {
            break;
        }
        seen_digit = true;
        mantissa = mantissa.checked_mul(10)?.checked_add((d - b'0') as i128)?;
        i += 1;
    }
    // Fraction digits.
    if t.get(i) == Some(&b'.') {
        i += 1;
        while let Some(&d) = t.get(i) {
            if !d.is_ascii_digit() {
                break;
            }
            seen_digit = true;
            mantissa = mantissa.checked_mul(10)?.checked_add((d - b'0') as i128)?;
            scale = scale.saturating_add(1);
            i += 1;
        }
    }
    if !seen_digit {
        return None;
    }

    // Optional exponent.
    if i < t.len() {
        if !matches!(t[i], b'e' | b'E') {
            return None;
        }
        i += 1;
        let exp_neg = match t.get(i) {
            Some(b'-') => {
                i += 1;
                true
            }
            Some(b'+') => {
                i += 1;
                false
            }
            _ => false,
        };
        let start = i;
        let mut exp: i64 = 0;
        while i < t.len() {
            let d = t[i];
            if !d.is_ascii_digit() {
                return None;
            }
            exp = exp.saturating_mul(10).saturating_add((d - b'0') as i64);
            i += 1;
        }
        if i == start {
            return None;
        }
        let exp = if exp_neg { -exp } else { exp };

        // Apply the exponent to the scale, keeping the value unchanged.
        if exp >= 0 {
            let e = usize::try_from(exp).unwrap_or(usize::MAX);
            if scale >= e {
                scale -= e;
            } else {
                let diff = e - scale;
                mantissa = mantissa.saturating_mul(pow10(u32::try_from(diff).unwrap_or(u32::MAX)));
                scale = 0;
            }
        } else {
            let e = usize::try_from(exp.unsigned_abs()).unwrap_or(usize::MAX);
            scale = scale.saturating_add(e);
        }
    }

    // Bound the scale so a later pow10-based rescale cannot exceed i128.
    if scale > MAX_DEC_SCALE {
        let drop = scale - MAX_DEC_SCALE;
        mantissa = div_round(mantissa, pow10(u32::try_from(drop).unwrap_or(u32::MAX)));
        scale = MAX_DEC_SCALE;
    }

    Some((if neg { -mantissa } else { mantissa }, scale))
}

/// Append the decimal digits of `n` to `out`.
fn push_u128(out: &mut String, mut n: u128) {
    // u128::MAX has 39 decimal digits.
    let mut buf = [0u8; 39];
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    // ASCII digits are always valid UTF-8.
    if let Ok(s) = std::str::from_utf8(&buf[i..]) {
        out.push_str(s);
    }
}

/// Render `v / 10^scale` with exactly `scale` fraction digits.
fn format_dec(v: i128, scale: usize) -> String {
    if scale == 0 {
        return v.to_string();
    }
    let neg = v < 0;
    let a = v.unsigned_abs();
    if scale > MAX_DEC_SCALE {
        // Not reachable through SQL (scale is clamped to 12); keep the
        // historical formatter so behaviour stays exact at every scale.
        let p = pow10(u32::try_from(scale).unwrap_or(u32::MAX)) as u128;
        return format!(
            "{}{}.{:0width$}",
            if neg { "-" } else { "" },
            a / p,
            a % p,
            width = scale
        );
    }
    let p = POW10[scale] as u128;
    // One division: the integer part, then the remainder by multiplication.
    let ip = a / p;
    let fp = a - ip * p;

    let mut out = String::with_capacity(scale + 40);
    if neg {
        out.push('-');
    }
    push_u128(&mut out, ip);
    out.push('.');
    let mut buf = [0u8; 39];
    let mut i = buf.len();
    let mut f = fp;
    while f != 0 {
        i -= 1;
        buf[i] = b'0' + (f % 10) as u8;
        f /= 10;
    }
    for _ in (buf.len() - i)..scale {
        out.push('0');
    }
    if let Ok(s) = std::str::from_utf8(&buf[i..]) {
        out.push_str(s);
    }
    out
}

fn dec_bin(a: &str, b: &str, scale: usize, op: impl Fn(i128, i128) -> i128) -> Option<String> {
    let (x, sx) = parse_dec(a)?;
    let (y, sy) = parse_dec(b)?;
    // Bring both operands to a common scale first so the exact sum/difference
    // is rounded only once, at the requested output scale.
    let common = sx.max(sy);
    let x = rescale(x, sx, common);
    let y = rescale(y, sy, common);
    Some(format_dec(rescale(op(x, y), common, scale), scale))
}

fn dec_add(a: &str, b: &str, scale: usize) -> Option<String> {
    dec_bin(a, b, scale, |x, y| x.saturating_add(y))
}

fn dec_sub(a: &str, b: &str, scale: usize) -> Option<String> {
    dec_bin(a, b, scale, |x, y| x.saturating_sub(y))
}

fn dec_mul(a: &str, b: &str, scale: usize) -> Option<String> {
    let (x, sx) = parse_dec(a)?;
    let (y, sy) = parse_dec(b)?;
    let raw = x.saturating_mul(y);
    let cur = sx.saturating_add(sy);
    Some(format_dec(rescale(raw, cur, scale), scale))
}

fn dec_div(a: &str, b: &str, scale: usize) -> Option<String> {
    let (x, sx) = parse_dec(a)?;
    let (y, sy) = parse_dec(b)?;
    if y == 0 {
        return None;
    }
    // value = x / y * 10^(scale + sy - sx); shift whichever side needs it to
    // keep the i128 operands as small as possible.
    let exp = scale as i128 - sx as i128 + sy as i128;
    let (numer, denom) = if exp >= 0 {
        (
            x.saturating_mul(pow10(u32::try_from(exp).unwrap_or(u32::MAX))),
            y,
        )
    } else {
        (
            x,
            y.saturating_mul(pow10(u32::try_from(-exp).unwrap_or(u32::MAX))),
        )
    };
    let (numer, denom) = if denom < 0 {
        (numer.saturating_neg(), denom.saturating_neg())
    } else {
        (numer, denom)
    };
    if denom == 0 {
        return None;
    }
    Some(format_dec(div_round(numer, denom), scale))
}

/// Compare two decimal literals numerically: `-1`, `0` or `1`.
///
/// Exact while both values fit the i128 mantissa range; beyond that the same
/// saturating parse as the arithmetic functions applies. `None` when either
/// literal is invalid.
fn dec_cmp(a: &str, b: &str) -> Option<i64> {
    let (x, sx) = parse_dec(a)?;
    let (y, sy) = parse_dec(b)?;
    let common = sx.max(sy);
    let x = rescale(x, sx, common);
    let y = rescale(y, sy, common);
    Some(match x.cmp(&y) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    })
}

/// Round a REAL to `scale` decimals using its shortest decimal
/// representation, so `1.005` rounds to `1.01` rather than to the nearest
/// binary double. Non-finite values return `None`.
fn dec_round_f64(x: f64, scale: usize) -> Option<String> {
    if !x.is_finite() {
        return None;
    }
    let repr = format!("{}", x);
    match parse_dec(&repr) {
        Some((v, s)) => Some(format_dec(rescale(v, s, scale), scale)),
        // Magnitudes beyond i128 fall back to std's formatter (no panic).
        None => Some(format!("{:.*}", scale, x)),
    }
}

// ---------------------------------------------------------------------------
// Numeric helpers
// ---------------------------------------------------------------------------

fn pct_f64(part: f64, whole: f64) -> Option<f64> {
    if !part.is_finite() || !whole.is_finite() || whole == 0.0 {
        return None;
    }
    let r = part / whole * 100.0;
    if r.is_finite() {
        Some(r)
    } else {
        None
    }
}

fn clamp_f64(x: f64, lo: f64, hi: f64) -> Option<f64> {
    if !x.is_finite() || !lo.is_finite() || !hi.is_finite() || lo > hi {
        return None;
    }
    Some(x.clamp(lo, hi))
}

fn safe_div(a: f64, b: f64) -> Option<f64> {
    if !a.is_finite() || !b.is_finite() || b == 0.0 {
        return None;
    }
    let r = a / b;
    if r.is_finite() {
        Some(r)
    } else {
        None
    }
}

fn int_pow(base: i64, exp: i64) -> Option<i64> {
    if exp < 0 {
        return None;
    }
    let mut acc: i64 = 1;
    let mut b = base;
    let mut e = exp as u64;
    while e > 0 {
        if e & 1 == 1 {
            acc = acc.checked_mul(b)?;
        }
        e >>= 1;
        if e > 0 {
            b = b.checked_mul(b)?;
        }
    }
    Some(acc)
}

fn is_pow2(n: i64) -> bool {
    n > 0 && (n as u64).is_power_of_two()
}

fn next_pow2(n: i64) -> Option<i64> {
    if n <= 0 {
        return Some(1);
    }
    let p = (n as u64).checked_next_power_of_two()?;
    i64::try_from(p).ok()
}

fn bit_count(n: i64) -> i64 {
    // Count set bits of the 64-bit two's-complement representation.
    (n as u64).count_ones() as i64
}

// ---------------------------------------------------------------------------
// Number theory
// ---------------------------------------------------------------------------

fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let t = b;
        b = a % b;
        a = t;
    }
    a
}

/// GCD of |a| and |b|; `None` when the true GCD (2^63 for i64::MIN) does not
/// fit in i64.
fn gcd_i64(a: i64, b: i64) -> Option<i64> {
    i64::try_from(gcd_u64(a.unsigned_abs(), b.unsigned_abs())).ok()
}

/// LCM of |a| and |b|; `None` when it overflows i64.
fn lcm_i64(a: i64, b: i64) -> Option<i64> {
    let a = a.unsigned_abs();
    let b = b.unsigned_abs();
    if a == 0 || b == 0 {
        return Some(0);
    }
    let g = gcd_u64(a, b);
    let l = (a / g).checked_mul(b)?;
    i64::try_from(l).ok()
}

/// `a * b mod m`, using 64-bit arithmetic whenever the product fits.
#[inline]
fn mul_mod(a: u64, b: u64, m: u64) -> u64 {
    if m <= u32::MAX as u64 {
        // a, b < m <= 2^32-1, so a * b cannot overflow u64.
        (a * b) % m
    } else {
        ((a as u128 * b as u128) % m as u128) as u64
    }
}

/// `base^exp mod m`. The 32-bit fast path is chosen once per call, so the
/// inner loop does not re-test the operand width on every multiplication.
fn pow_mod(base: u64, exp: u64, m: u64) -> u64 {
    if m <= u32::MAX as u64 {
        pow_mod_u32(base, exp, m)
    } else {
        pow_mod_u128(base, exp, m)
    }
}

fn pow_mod_u32(mut base: u64, mut exp: u64, m: u64) -> u64 {
    let mut acc: u64 = 1;
    base %= m;
    while exp > 0 {
        if exp & 1 == 1 {
            // Every operand is below 2^32, so the product fits in u64.
            acc = acc * base % m;
        }
        base = base * base % m;
        exp >>= 1;
    }
    acc
}

fn pow_mod_u128(mut base: u64, mut exp: u64, m: u64) -> u64 {
    let mut acc: u64 = 1;
    base %= m;
    while exp > 0 {
        if exp & 1 == 1 {
            acc = ((acc as u128 * base as u128) % m as u128) as u64;
        }
        base = ((base as u128 * base as u128) % m as u128) as u64;
        exp >>= 1;
    }
    acc
}

/// The seven witnesses proven to decide primality for every `u64`.
const MR64_WITNESSES: [u64; 7] = [2, 325, 9375, 28178, 450775, 9780504, 1795265022];

/// One Miller-Rabin pass. `n` must be odd, `n > 3` and `d * 2^s == n - 1`.
fn mr_test(n: u64, d: u64, s: u32, witnesses: &[u64]) -> bool {
    'witness: for &a in witnesses {
        let a = a % n;
        if a == 0 {
            continue;
        }
        let mut x = pow_mod(a, d, n);
        if x == 1 || x == n - 1 {
            continue;
        }
        for _ in 1..s {
            x = mul_mod(x, x, n);
            if x == n - 1 {
                continue 'witness;
            }
        }
        return false;
    }
    true
}

/// Deterministic Miller-Rabin for the full i64 range.
///
/// Small primes are tried first, then the witness set is picked by
/// magnitude: each tight set is proven for its bound and the seven-witness
/// set is proven for every `u64`. Handles negatives, 0 and 1 as non-prime.
fn is_prime(n: i64) -> bool {
    if n < 2 {
        return false;
    }
    let n = n as u64;
    for p in [2u64, 3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37] {
        if n == p {
            return true;
        }
        if n.is_multiple_of(p) {
            return false;
        }
    }
    let mut d = n - 1;
    let s = d.trailing_zeros();
    d >>= s;
    let witnesses: &[u64] = if n < 1_373_653 {
        &[2, 3]
    } else if n < 25_326_001 {
        &[2, 3, 5]
    } else if n < 3_215_031_751 {
        &[2, 3, 5, 7]
    } else if n < 3_474_749_660_383 {
        &[2, 3, 5, 7, 11, 13]
    } else if n < 341_550_071_728_321 {
        &[2, 3, 5, 7, 11, 13, 17]
    } else {
        &MR64_WITNESSES
    };
    mr_test(n, d, s, witnesses)
}

/// `0! ..= 20!`, the factorials that fit in i64.
const FACTORIAL: [i64; 21] = [
    1,
    1,
    2,
    6,
    24,
    120,
    720,
    5040,
    40320,
    362880,
    3628800,
    39916800,
    479001600,
    6227020800,
    87178291200,
    1307674368000,
    20922789888000,
    355687428096000,
    6402373705728000,
    121645100408832000,
    2432902008176640000,
];

/// `n!` for 0..=20 (the largest range that fits in i64); `None` outside it.
fn factorial(n: i64) -> Option<i64> {
    usize::try_from(n)
        .ok()
        .and_then(|i| FACTORIAL.get(i).copied())
}

/// `fib(n)` for 0..=92 (fib(93) exceeds i64); computed in u128 so the
/// intermediate fib(93) cannot overflow. `None` outside the range.
fn fib(n: i64) -> Option<i64> {
    if !(0..=92).contains(&n) {
        return None;
    }
    let (mut a, mut b) = (0u128, 1u128);
    for _ in 0..n {
        let t = a + b;
        a = b;
        b = t;
    }
    Some(a as i64)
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

    fn real(db: &Connection, sql: &str) -> rusqlite::Result<Option<f64>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    #[test]
    fn decimal_arithmetic_rounds_half_away_from_zero() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT dec_add('0.1', '0.2', 2)")?,
            Some("0.30".into())
        );
        assert_eq!(
            text(&db, "SELECT dec_add('0.19', '0.01', 1)")?,
            Some("0.2".into())
        );
        assert_eq!(
            text(&db, "SELECT dec_add('-0.15', '0', 1)")?,
            Some("-0.2".into())
        );
        assert_eq!(
            text(&db, "SELECT dec_sub('1', '0.005', 2)")?,
            Some("1.00".into())
        );
        assert_eq!(
            text(&db, "SELECT dec_mul('1.5', '2.5', 2)")?,
            Some("3.75".into())
        );
        assert_eq!(
            text(&db, "SELECT dec_mul('1.234', '5.678', 2)")?,
            Some("7.01".into())
        );
        Ok(())
    }

    #[test]
    fn decimal_parser_handles_exponents_and_rejects_garbage() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT dec_add('1e3', '1', 0)")?,
            Some("1001".into())
        );
        assert_eq!(
            text(&db, "SELECT dec_add('.5', '.5', 0)")?,
            Some("1".into())
        );
        assert_eq!(
            text(&db, "SELECT dec_add('1.5e-1', '0', 1)")?,
            Some("0.2".into())
        );
        for bad in ["''", "'abc'", "'1.2.3'", "'1e'", "'-'", "'.'", "NULL"] {
            let sql = format!("SELECT dec_add({}, '1', 2)", bad);
            assert_eq!(text(&db, &sql)?, None, "input {bad} should yield NULL");
        }
        Ok(())
    }

    #[test]
    fn decimal_division_precision_and_zero_divisor() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT dec_div('2', '3', 2)")?,
            Some("0.67".into())
        );
        assert_eq!(
            text(&db, "SELECT dec_div('1', '3', 4)")?,
            Some("0.3333".into())
        );
        assert_eq!(
            text(&db, "SELECT dec_div('-1', '2', 0)")?,
            Some("-1".into())
        );
        assert_eq!(
            text(&db, "SELECT dec_div('1e3', '4', 2)")?,
            Some("250.00".into())
        );
        assert_eq!(text(&db, "SELECT dec_div('1', '0', 2)")?, None);
        assert_eq!(text(&db, "SELECT dec_div('1', '0.000', 2)")?, None);
        Ok(())
    }

    #[test]
    fn integer_number_theory_handles_extremes() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(int(&db, "SELECT gcd(-12, 18)")?, Some(6));
        assert_eq!(int(&db, "SELECT gcd(0, 0)")?, Some(0));
        assert_eq!(int(&db, "SELECT lcm(4, 6)")?, Some(12));
        assert_eq!(int(&db, "SELECT lcm(0, 7)")?, Some(0));
        // lcm(i64::MAX, 2) overflows i64 -> NULL instead of wrapping.
        assert_eq!(int(&db, "SELECT lcm(9223372036854775807, 2)")?, None);

        assert_eq!(int(&db, "SELECT factorial(0)")?, Some(1));
        assert_eq!(int(&db, "SELECT factorial(20)")?, Some(2432902008176640000));
        assert_eq!(int(&db, "SELECT factorial(21)")?, None);
        assert_eq!(int(&db, "SELECT fib(0)")?, Some(0));
        // fib(92) is the largest Fibonacci number that fits in i64.
        assert_eq!(int(&db, "SELECT fib(92)")?, Some(7540113804746346429));
        assert_eq!(int(&db, "SELECT fib(93)")?, None);

        assert_eq!(int(&db, "SELECT is_prime(-7)")?, Some(0));
        assert_eq!(int(&db, "SELECT is_prime(1)")?, Some(0));
        assert_eq!(int(&db, "SELECT is_prime(2)")?, Some(1));
        assert_eq!(int(&db, "SELECT is_prime(1000000007)")?, Some(1));
        // 2^61 - 1 (Mersenne prime) exercises the Miller-Rabin path.
        assert_eq!(int(&db, "SELECT is_prime(2305843009213693951)")?, Some(1));
        assert_eq!(int(&db, "SELECT is_prime(3000000021)")?, Some(0));
        Ok(())
    }

    #[test]
    fn extension_helpers_cover_domains_and_types() -> rusqlite::Result<()> {
        let db = setup()?;
        // dec_round accepts INTEGER x and REAL scale (rusqlite is strict).
        assert_eq!(
            text(&db, "SELECT dec_round(1.005, 2)")?,
            Some("1.01".into())
        );
        assert_eq!(
            text(&db, "SELECT dec_round(-1.005, 2)")?,
            Some("-1.01".into())
        );
        assert_eq!(text(&db, "SELECT dec_round(5, 2.0)")?, Some("5.00".into()));
        assert_eq!(text(&db, "SELECT dec_round(1e308 * 10, 2)")?, None);

        assert_eq!(real(&db, "SELECT pct(50, 200)")?, Some(25.0));
        assert_eq!(real(&db, "SELECT pct(1, 0)")?, None);
        assert_eq!(real(&db, "SELECT clamp(5, 0, 10)")?, Some(5.0));
        assert_eq!(real(&db, "SELECT clamp(5, 10, 0)")?, None);

        assert_eq!(real(&db, "SELECT safe_div(10, 4)")?, Some(2.5));
        assert_eq!(real(&db, "SELECT safe_div(1, 0)")?, None);
        assert_eq!(int(&db, "SELECT int_pow(2, 10)")?, Some(1024));
        assert_eq!(int(&db, "SELECT int_pow(-2, 63)")?, Some(i64::MIN));
        assert_eq!(int(&db, "SELECT int_pow(2, 63)")?, None);
        assert_eq!(int(&db, "SELECT int_pow(2, -1)")?, None);

        assert_eq!(int(&db, "SELECT is_pow2(64)")?, Some(1));
        assert_eq!(int(&db, "SELECT is_pow2(0)")?, Some(0));
        assert_eq!(int(&db, "SELECT is_pow2(-8)")?, Some(0));
        assert_eq!(int(&db, "SELECT next_pow2(5)")?, Some(8));
        assert_eq!(int(&db, "SELECT next_pow2(0)")?, Some(1));
        // 2^62 + 1 would round up to 2^63, which does not fit in i64.
        assert_eq!(int(&db, "SELECT next_pow2(4611686018427387905)")?, None);
        assert_eq!(int(&db, "SELECT bit_count(255)")?, Some(8));
        assert_eq!(int(&db, "SELECT bit_count(-1)")?, Some(64));
        Ok(())
    }

    #[test]
    fn decimal_scale_is_clamped_and_exponents_normalise() -> rusqlite::Result<()> {
        let db = setup()?;
        // The output scale argument is clamped to 0..=12.
        assert_eq!(
            text(&db, "SELECT dec_add('1.5', '1', -3)")?,
            Some("3".into())
        );
        assert_eq!(
            text(&db, "SELECT dec_add('1', '0', 13)")?,
            Some("1.000000000000".into())
        );
        assert_eq!(
            text(&db, "SELECT dec_add('0.0000000000001', '0', 13)")?,
            Some("0.000000000000".into())
        );
        // Exponent forms, including an explicit '+' sign.
        assert_eq!(
            text(&db, "SELECT dec_add('1E3', '0', 0)")?,
            Some("1000".into())
        );
        assert_eq!(
            text(&db, "SELECT dec_add('+2.5e+2', '0', 1)")?,
            Some("250.0".into())
        );
        assert_eq!(
            text(&db, "SELECT dec_mul('1e-3', '1e3', 2)")?,
            Some("1.00".into())
        );
        // Negative zero normalises to plain zero.
        assert_eq!(
            text(&db, "SELECT dec_add('-0.0', '0', 1)")?,
            Some("0.0".into())
        );
        Ok(())
    }

    #[test]
    fn decimal_i128_boundaries_and_invalid_literals() -> rusqlite::Result<()> {
        let db = setup()?;
        let max = "170141183460469231731687303715884105727";
        assert_eq!(
            text(&db, &format!("SELECT dec_add('{max}', '0', 0)"))?,
            Some(max.into())
        );
        // i128::MAX + 1 does not fit -> NULL.
        assert_eq!(
            text(
                &db,
                "SELECT dec_add('170141183460469231731687303715884105728', '0', 0)"
            )?,
            None
        );
        for bad in [
            "'1 2'", "'--1'", "'1e+'", "'1e--2'", "'NaN'", "'Inf'", "'0x10'", "'1_000'",
        ] {
            let sql = format!("SELECT dec_add({}, '1', 2)", bad);
            assert_eq!(text(&db, &sql)?, None, "input {bad} should yield NULL");
        }
        Ok(())
    }

    #[test]
    fn dec_cmp_orders_decimals_exactly() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(int(&db, "SELECT dec_cmp('0.1', '0.10')")?, Some(0));
        assert_eq!(int(&db, "SELECT dec_cmp('-0', '0')")?, Some(0));
        assert_eq!(int(&db, "SELECT dec_cmp('-2', '1')")?, Some(-1));
        assert_eq!(int(&db, "SELECT dec_cmp('1e3', '999.999')")?, Some(1));
        assert_eq!(int(&db, "SELECT dec_cmp('1.234', '1.2340')")?, Some(0));
        assert_eq!(int(&db, "SELECT dec_cmp('abc', '1')")?, None);
        assert_eq!(int(&db, "SELECT dec_cmp('1', NULL)")?, None);
        Ok(())
    }

    #[test]
    fn integer_helpers_cover_i64_extremes() -> rusqlite::Result<()> {
        let db = setup()?;
        // The true GCD of i64::MIN and 0 is 2^63, which does not fit in i64.
        assert_eq!(int(&db, "SELECT gcd(-9223372036854775808, 0)")?, None);
        assert_eq!(int(&db, "SELECT gcd(-9223372036854775808, 2)")?, Some(2));
        assert_eq!(int(&db, "SELECT gcd(0, -5)")?, Some(5));
        assert_eq!(int(&db, "SELECT lcm(-9223372036854775808, 0)")?, Some(0));
        assert_eq!(int(&db, "SELECT lcm(-6, 4)")?, Some(12));

        assert_eq!(int(&db, "SELECT factorial(-1)")?, None);
        assert_eq!(int(&db, "SELECT factorial(19)")?, Some(121645100408832000));
        assert_eq!(int(&db, "SELECT fib(-1)")?, None);
        assert_eq!(int(&db, "SELECT fib(91)")?, Some(4660046610375530309));

        assert_eq!(int(&db, "SELECT int_pow(0, 0)")?, Some(1));
        assert_eq!(
            int(&db, "SELECT int_pow(-9223372036854775808, 1)")?,
            Some(i64::MIN)
        );
        assert_eq!(
            int(&db, "SELECT int_pow(-1, 9223372036854775807)")?,
            Some(-1)
        );
        assert_eq!(int(&db, "SELECT next_pow2(-5)")?, Some(1));
        assert_eq!(int(&db, "SELECT next_pow2(9223372036854775807)")?, None);
        assert_eq!(int(&db, "SELECT is_pow2(-9223372036854775808)")?, Some(0));
        assert_eq!(int(&db, "SELECT bit_count(-9223372036854775808)")?, Some(1));
        Ok(())
    }

    #[test]
    fn non_finite_reals_yield_null() -> rusqlite::Result<()> {
        let db = setup()?;
        // 1e308 * 10 overflows to +inf.
        assert_eq!(real(&db, "SELECT pct(1e308 * 10, 1)")?, None);
        assert_eq!(real(&db, "SELECT safe_div(1e308, 1e-308)")?, None);
        // NaN arguments arrive as SQL NULL.
        assert_eq!(real(&db, "SELECT clamp(1, 0.0 / 0.0, 2)")?, None);
        Ok(())
    }
}

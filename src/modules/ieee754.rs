//! IEEE 754 binary64 helpers: decompose a REAL into its fields, rebuild one
//! from parts, convert between REAL, 8-byte little-endian BLOB and 64-bit
//! hex, step to adjacent representable values, and measure the local ULP.
//!
//! binary64 is laid out as 1 sign bit, 11 biased exponent bits and 52
//! fraction bits. The decomposition mirrors that layout:
//! - `ieee754_sign` returns -1, 0 (zeros only) or 1,
//! - `ieee754_mantissa` returns the significand as an integer (the implicit
//!   leading bit is included for normal numbers, so it is up to 53 bits),
//! - `ieee754_exponent` returns the raw biased exponent field (0..=2047).
//!
//! For a finite normal number `x`:
//! `x = sign(x) * mantissa(x) * 2^(exponent(x) - 1075)`.
//!
//! Every function is total: no input can make it panic.

use crate::util::{flags, num, int, s};
use rusqlite::{Connection, Result};

pub fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function("ieee754_mantissa", 1, flags(), |ctx| {
        Ok(mantissa_of(num(ctx, 0)?))
    })?;
    db.create_scalar_function("ieee754_exponent", 1, flags(), |ctx| {
        Ok(exponent_of(num(ctx, 0)?))
    })?;
    db.create_scalar_function("ieee754_sign", 1, flags(), |ctx| {
        Ok(sign_of(num(ctx, 0)?))
    })?;
    db.create_scalar_function("ieee754_from_parts", 3, flags(), |ctx| {
        Ok(from_parts(int(ctx, 0)?, int(ctx, 1)?, int(ctx, 2)?))
    })?;
    db.create_scalar_function("ieee754_to_blob", 1, flags(), |ctx| {
        Ok(num(ctx, 0)?.to_bits().to_le_bytes().to_vec())
    })?;
    db.create_scalar_function("ieee754_from_blob", 1, flags(), |ctx| {
        let bytes: Option<Vec<u8>> = ctx.get(0)?;
        Ok(bytes.and_then(|b| from_blob(&b)))
    })?;
    db.create_scalar_function("ieee754_bits", 1, flags(), |ctx| {
        Ok(bits_hex(num(ctx, 0)?))
    })?;
    db.create_scalar_function("ieee754_from_bits", 1, flags(), |ctx| {
        match parse_bits(&s(ctx, 0)?) {
            Some(bits) => Ok(f64::from_bits(bits)),
            None => Err(crate::util::err(
                "ieee754_from_bits: expected 1 to 16 hexadecimal digits",
            )),
        }
    })?;
    db.create_scalar_function("ieee754_next", 1, flags(), |ctx| Ok(next_up(num(ctx, 0)?)))?;
    db.create_scalar_function("ieee754_prev", 1, flags(), |ctx| {
        Ok(next_down(num(ctx, 0)?))
    })?;
    db.create_scalar_function("ieee754_is_subnormal", 1, flags(), |ctx| {
        Ok(if is_subnormal(num(ctx, 0)?) { 1i64 } else { 0i64 })
    })?;
    db.create_scalar_function("ieee754_ulp", 1, flags(), |ctx| Ok(ulp_of(num(ctx, 0)?)))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// field decomposition
// ---------------------------------------------------------------------------

const EXP_MASK: u64 = 0x7ff0_0000_0000_0000;
const FRAC_MASK: u64 = 0x000f_ffff_ffff_ffff;
const EXP_SHIFT: u32 = 52;

/// Raw biased exponent field.
fn exponent_of(x: f64) -> i64 {
    ((x.to_bits() & EXP_MASK) >> EXP_SHIFT) as i64
}

/// Raw 52-bit fraction field.
fn fraction_of(x: f64) -> u64 {
    x.to_bits() & FRAC_MASK
}

/// Significand as an integer. Normal numbers and the special values carry
/// the implicit leading bit (2^52); subnormals and zero do not.
fn mantissa_of(x: f64) -> i64 {
    let implicit = if exponent_of(x) == 0 {
        0
    } else {
        1u64 << EXP_SHIFT
    };
    (fraction_of(x) | implicit) as i64
}

/// -1 / 0 / 1. Both zeros return 0 (the sign bit of -0.0 is dropped); every
/// other value, NaN included, follows its IEEE sign bit.
fn sign_of(x: f64) -> i64 {
    if x == 0.0 {
        0
    } else if x.is_sign_negative() {
        -1
    } else {
        1
    }
}

/// `sign * mantissa * 2^exponent` evaluated with ordinary f64 arithmetic,
/// so overflow yields +/-infinity and `0 * infinity` yields NaN.
fn from_parts(sign: i64, mantissa: i64, exponent: i64) -> f64 {
    sign as f64 * pow2_scale(mantissa as f64, exponent)
}

/// `m * 2^e` computed in two halves. Scaling by a power of two is exact
/// while the intermediate stays in range, so splitting avoids losing
/// representable results: `2^52 * 2^-1075` would flush to zero through a
/// single `2^-1075` factor, but is the normal number `2^-1023` when done as
/// `(2^52 * 2^-537) * 2^-538`.
fn pow2_scale(m: f64, e: i64) -> f64 {
    if m == 0.0 {
        return m;
    }
    let half = e / 2;
    let rest = e - half;
    let pow = |k: i64| 2f64.powi(k.clamp(-1100, 1100) as i32);
    m * pow(half) * pow(rest)
}

/// True for nonzero values whose exponent field is zero (they have no
/// implicit leading bit). Zero itself is not subnormal.
fn is_subnormal(x: f64) -> bool {
    exponent_of(x) == 0 && fraction_of(x) != 0
}

// ---------------------------------------------------------------------------
// representations
// ---------------------------------------------------------------------------

/// 16 lowercase hex digits of the raw bit pattern.
fn bits_hex(x: f64) -> String {
    format!("{:016x}", x.to_bits())
}

/// Parses 1..=16 hex digits with an optional `0x` / `0X` prefix and
/// surrounding whitespace. Returns None on anything else.
fn parse_bits(text: &str) -> Option<u64> {
    let t = text.trim();
    let t = match t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        Some(rest) => rest,
        None => t,
    };
    if t.is_empty() || t.len() > 16 || !t.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(t, 16).ok()
}

/// 8-byte little-endian bit pattern to REAL; None for any other length.
fn from_blob(bytes: &[u8]) -> Option<f64> {
    let arr: [u8; 8] = bytes.try_into().ok()?;
    Some(f64::from_bits(u64::from_le_bytes(arr)))
}

// ---------------------------------------------------------------------------
// adjacency
// ---------------------------------------------------------------------------

/// Next representable value toward +infinity (saturates at +infinity).
fn next_up(x: f64) -> f64 {
    if x.is_nan() || x == f64::INFINITY {
        return x;
    }
    if x == 0.0 {
        // Also reached for -0.0: the first value above zero is the smallest
        // positive subnormal.
        return f64::from_bits(1);
    }
    let bits = x.to_bits();
    f64::from_bits(if x > 0.0 { bits + 1 } else { bits - 1 })
}

/// Next representable value toward -infinity (saturates at -infinity).
fn next_down(x: f64) -> f64 {
    if x.is_nan() || x == f64::NEG_INFINITY {
        return x;
    }
    if x == 0.0 {
        return f64::from_bits(0x8000_0000_0000_0001);
    }
    let bits = x.to_bits();
    f64::from_bits(if x > 0.0 { bits - 1 } else { bits + 1 })
}

// ---------------------------------------------------------------------------
// ulp
// ---------------------------------------------------------------------------

/// Spacing of representable values around `x`, i.e. the size of one unit in
/// the last place of the binade containing `x`.
///
/// Zero and subnormals share the fixed spacing 2^-1074; normals use
/// `2^(exponent - 1075)`; NaN stays NaN and infinity stays infinity.
fn ulp_of(x: f64) -> f64 {
    let x = x.abs();
    if x.is_nan() || x.is_infinite() {
        return x;
    }
    let exp = exponent_of(x) as u64;
    if exp == 0 {
        f64::from_bits(1)
    } else if exp <= EXP_SHIFT as u64 {
        // Normal, but the spacing itself is still subnormal: 2^(exp - 1075).
        f64::from_bits(1u64 << (exp - 1))
    } else {
        f64::from_bits((exp - EXP_SHIFT as u64) << EXP_SHIFT)
    }
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::*;

    fn db() -> Result<Connection> {
        let conn = Connection::open_in_memory()?;
        register(&conn)?;
        Ok(conn)
    }

    fn real(db: &Connection, sql: &str) -> Result<f64> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn int_val(db: &Connection, sql: &str) -> Result<i64> {
        db.query_row(sql, [], |row| row.get(0))
    }

    #[test]
    fn fields_match_the_binary64_layout() -> Result<()> {
        let db = db()?;
        // 1.0 = 0x3ff0000000000000: biased exponent 1023, fraction 0.
        assert_eq!(int_val(&db, "select ieee754_exponent(1.0)")?, 1023);
        assert_eq!(int_val(&db, "select ieee754_mantissa(1.0)")?, 1i64 << 52);
        // 1.5 = 1.1b * 2^0: significand 1.5 * 2^52.
        assert_eq!(int_val(&db, "select ieee754_mantissa(1.5)")?, 3i64 << 51);
        assert_eq!(int_val(&db, "select ieee754_exponent(0.5)")?, 1022);
        // Subnormals have no implicit bit and a zero exponent field.
        assert_eq!(
            int_val(&db, "select ieee754_exponent(ieee754_from_bits('1'))")?,
            0
        );
        assert_eq!(
            int_val(&db, "select ieee754_mantissa(ieee754_from_bits('1'))")?,
            1
        );
        // Zeros collapse to 0; other values follow the sign bit.
        assert_eq!(int_val(&db, "select ieee754_sign(-2.5)")?, -1);
        assert_eq!(int_val(&db, "select ieee754_sign(2.5)")?, 1);
        assert_eq!(int_val(&db, "select ieee754_sign(0.0)")?, 0);
        assert_eq!(int_val(&db, "select ieee754_sign(-0.0)")?, 0);
        Ok(())
    }

    #[test]
    fn parts_rebuild_the_value() -> Result<()> {
        let db = db()?;
        // For normals: x = significand * 2^(biased exponent - 1075).
        let rebuilt: i64 = db.query_row(
            "select ieee754_from_parts(ieee754_sign(1234.5), ieee754_mantissa(1234.5), \
             ieee754_exponent(1234.5) - 1075) = 1234.5",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(rebuilt, 1);
        assert_eq!(real(&db, "select ieee754_from_parts(1, 1, 10)")?, 1024.0);
        assert_eq!(real(&db, "select ieee754_from_parts(-1, 3, -1)")?, -1.5);
        assert_eq!(real(&db, "select ieee754_from_parts(0, 7, 100)")?, 0.0);
        // Large exponents must not flush a representable result to zero.
        assert_eq!(
            real(
                &db,
                "select ieee754_from_parts(1, 4503599627370496, -1075)"
            )?,
            2f64.powi(-1023)
        );
        Ok(())
    }

    #[test]
    fn blob_and_hex_round_trip() -> Result<()> {
        let db = db()?;
        let hex: String = db.query_row("select ieee754_bits(1.5)", [], |r| r.get(0))?;
        assert_eq!(hex, "3ff8000000000000");
        assert_eq!(
            real(&db, "select ieee754_from_bits('3FF8000000000000')")?,
            1.5
        );
        // Optional prefix and short forms are accepted.
        assert_eq!(
            real(&db, "select ieee754_from_bits('0x1')")?,
            f64::from_bits(1)
        );
        // 8-byte little-endian layout: 1.5 -> 00 00 00 00 00 00 f8 3f.
        let blob_hex: String =
            db.query_row("select hex(ieee754_to_blob(1.5))", [], |r| r.get(0))?;
        assert_eq!(blob_hex, "000000000000F83F");
        assert_eq!(
            real(&db, "select ieee754_from_blob(ieee754_to_blob(-123.25))")?,
            -123.25
        );
        let len: i64 = db.query_row("select length(ieee754_to_blob(1.0))", [], |r| r.get(0))?;
        assert_eq!(len, 8);
        // Wrong length or NULL input yields NULL instead of an error.
        let null: Option<f64> = db.query_row("select ieee754_from_blob(x'0001')", [], |r| {
            r.get(0)
        })?;
        assert_eq!(null, None);
        let null: Option<f64> =
            db.query_row("select ieee754_from_blob(NULL)", [], |r| r.get(0))?;
        assert_eq!(null, None);
        // Malformed hex text is an error, not a silent NaN.
        assert!(db
            .query_row("select ieee754_from_bits('zz')", [], |r| r.get::<_, f64>(0))
            .is_err());
        assert!(db
            .query_row(
                "select ieee754_from_bits('1234567890abcdef0')",
                [],
                |r| r.get::<_, f64>(0)
            )
            .is_err());
        Ok(())
    }

    #[test]
    fn adjacency_ulp_and_subnormals() -> Result<()> {
        let db = db()?;
        assert_eq!(real(&db, "select ieee754_next(1.0)")?, 1.0 + f64::EPSILON);
        assert_eq!(
            real(&db, "select ieee754_prev(1.0)")?,
            1.0 - f64::EPSILON / 2.0
        );
        // Stepping away from zero crosses into the subnormals.
        assert_eq!(real(&db, "select ieee754_next(0.0)")?, f64::from_bits(1));
        assert_eq!(
            real(&db, "select ieee754_prev(-0.0)")?,
            -f64::from_bits(1)
        );
        // Saturation at the ends of the range.
        assert!(real(
            &db,
            "select ieee754_next(ieee754_from_bits('7fefffffffffffff'))"
        )?
        .is_infinite());
        assert_eq!(
            real(
                &db,
                "select ieee754_prev(ieee754_from_bits('7ff0000000000000'))"
            )?,
            f64::MAX
        );
        // ulp is the spacing of the surrounding binade.
        assert_eq!(real(&db, "select ieee754_ulp(1.0)")?, f64::EPSILON);
        assert_eq!(real(&db, "select ieee754_ulp(-1.0)")?, f64::EPSILON);
        assert_eq!(real(&db, "select ieee754_ulp(0.0)")?, f64::from_bits(1));
        assert_eq!(
            real(
                &db,
                "select ieee754_ulp(ieee754_from_bits('7fefffffffffffff'))"
            )?,
            2f64.powi(971)
        );
        // Zero is not subnormal; the smallest positive value is.
        assert_eq!(int_val(&db, "select ieee754_is_subnormal(0.0)")?, 0);
        assert_eq!(
            int_val(&db, "select ieee754_is_subnormal(ieee754_from_bits('1'))")?,
            1
        );
        assert_eq!(
            int_val(
                &db,
                "select ieee754_is_subnormal(2.2250738585072014e-308)"
            )?,
            0
        );
        Ok(())
    }
}
